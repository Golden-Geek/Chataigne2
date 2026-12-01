use super::super::super::selection::{
    keyboard_specific_device_selected, selected_keyboard_device, selection_matches_keyboard,
};
use super::*;
use serde::Deserialize;
use std::{
    collections::VecDeque,
    env,
    io::{Read, Seek, SeekFrom},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::Instant,
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS, MAX_DEVICE_ID_LEN,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

mod protocol;
mod share;
use protocol::Keyboard;

const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_STATE_BYTES: usize = 512 * 1024;

pub(super) struct Input<P> {
    raw: P,
    raw_catalog: Vec<DiscoveredKeyboardDevice>,
    catalog: Option<Vec<DiscoveredKeyboardDevice>>,
    pending: VecDeque<KeyboardRuntimeEvent>,
    selection: String,
    capture: bool,
    session: Option<(DiscoveredKeyboardDevice, Keyboard)>,
    share: Option<(DiscoveredKeyboardDevice, share::Lease)>,
    share_error: Option<String>,
    status: Option<CaptureStatus>,
    retry_at: Instant,
}

impl<P: Provider> Input<P> {
    pub(super) fn new(raw: P) -> Self {
        Self {
            raw,
            raw_catalog: Vec::new(),
            catalog: None,
            pending: VecDeque::new(),
            selection: String::new(),
            capture: false,
            session: None,
            share: None,
            share_error: None,
            status: None,
            retry_at: Instant::now(),
        }
    }

    fn update_capture(&mut self, cancelled: &dyn Fn() -> bool) -> (CaptureStatus, Vec<KeyboardRuntimeEvent>) {
        if !self.capture {
            return (CaptureStatus::Off, Vec::new());
        }
        if !keyboard_specific_device_selected(&self.selection) {
            return (capture_requires_device(), Vec::new());
        }
        if let Some(error) = &self.share_error {
            return (CaptureStatus::Unavailable(error.clone()), Vec::new());
        }
        if let Some((_, lease)) = &self.share {
            match lease.ready() {
                Ok(true) => {}
                Ok(false) => return (waiting_for_approval(), Vec::new()),
                Err(error) => {
                    self.session = None;
                    self.share = None;
                    self.share_error = Some(error.clone());
                    return (CaptureStatus::Unavailable(error), Vec::new());
                }
            }
        }
        if let Some((device, keyboard)) = &mut self.session {
            match keyboard.poll() {
                Ok(events) => {
                    return (
                        CaptureStatus::Active,
                        events
                            .into_iter()
                            .map(|event| KeyboardRuntimeEvent::Input {
                                device: device.variant_id.clone(),
                                event,
                            })
                            .collect(),
                    )
                }
                Err(error) => {
                    self.session = None;
                    self.retry_at = Instant::now() + RETRY_DELAY;
                    return (CaptureStatus::Unavailable(error), Vec::new());
                }
            }
        }
        let Some(device) = selected_keyboard_device(&self.selection, &self.raw_catalog) else {
            return (
                CaptureStatus::Unavailable("Waiting for the selected USB keyboard.".into()),
                Vec::new(),
            );
        };
        if Instant::now() < self.retry_at {
            return (self.status.clone().unwrap_or_default(), Vec::new());
        }
        let result = self.open_selected(&device, cancelled);
        self.retry_at = Instant::now() + RETRY_DELAY;
        match result {
            Ok(Some(keyboard)) => {
                self.session = Some((device, keyboard));
                (CaptureStatus::Active, Vec::new())
            }
            Ok(None) => (waiting_for_approval(), Vec::new()),
            Err(error) => (CaptureStatus::Unavailable(error), Vec::new()),
        }
    }

    fn open_selected(
        &mut self,
        selected: &DiscoveredKeyboardDevice,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Keyboard>, String> {
        let instance =
            parent_usb_instance(&selected.variant_id).ok_or("Windows capture requires a dedicated USB keyboard.")?;
        let state = usbipd_state(cancelled)?;
        let mut matches = state
            .devices
            .iter()
            .filter(|row| row.instance_id.eq_ignore_ascii_case(&instance));
        let device = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or("The selected USB keyboard is unavailable in usbipd-win.")?;
        let bus = device
            .bus_id
            .as_deref()
            .filter(|id| valid_bus_id(id))
            .ok_or("The selected USB keyboard has no USB/IP bus ID.")?;
        if device.is_forced || device.client_ip_address.is_some() {
            return Err(
                "The selected USB keyboard must be shared without forcing and available for attachment.".into(),
            );
        }
        if cancelled() {
            return Err("USB keyboard capture cancelled.".into());
        }
        if device.persisted_guid.is_some() {
            return Keyboard::attach(bus, &instance, cancelled).map(Some);
        }
        if self.share.is_some() {
            return Err("Waiting for usbipd-win to report the temporary USB keyboard share.".into());
        }
        match share::Lease::start(&instance, bus) {
            Ok(lease) => {
                self.share = lease.map(|lease| (selected.clone(), lease));
                Ok(None)
            }
            Err(error) => {
                self.share_error = Some(error.clone());
                Err(error)
            }
        }
    }
}

fn waiting_for_approval() -> CaptureStatus {
    CaptureStatus::Unavailable("Waiting for Windows administrator approval to share the selected USB keyboard.".into())
}

impl<P: Provider> Provider for Input<P> {
    fn poll(&mut self) -> Result<Vec<KeyboardRuntimeEvent>, String> {
        self.poll_configured("auto", false, &|| false)
    }

    fn release_before_reconfigure(&mut self, selection: &str, capture: bool) {
        // Catalog normalization can change the stored spelling of the same selected device.
        let still_selected = |device: &DiscoveredKeyboardDevice| {
            capture && keyboard_specific_device_selected(selection) && selection_matches_keyboard(selection, device)
        };
        if !self.session.as_ref().is_some_and(|(device, _)| still_selected(device)) {
            self.session = None;
        }
        if !self.share.as_ref().is_some_and(|(device, _)| still_selected(device)) {
            self.share = None;
        }
    }

    fn poll_configured(
        &mut self,
        selection: &str,
        capture: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<KeyboardRuntimeEvent>, String> {
        let changed = self.selection != selection || self.capture != capture;
        if changed {
            self.release_before_reconfigure(selection, capture);
            self.selection = selection.into();
            self.capture = capture;
            self.pending.clear();
            self.status = None;
            self.share_error = None;
            self.retry_at = Instant::now();
        }
        if self.pending.is_empty() {
            let mut raw_keys = Vec::new();
            let mut catalog_changed = changed;
            for event in self.raw.poll()? {
                match event {
                    KeyboardRuntimeEvent::DevicesChanged(devices) => {
                        self.raw_catalog = devices;
                        catalog_changed = true;
                    }
                    KeyboardRuntimeEvent::Input { .. } => raw_keys.push(event),
                    KeyboardRuntimeEvent::CaptureChanged(_) => {}
                }
            }
            let attached = self.session.is_some();
            let (status, keys) = self.update_capture(cancelled);
            if let Some((device, _)) = &self.session {
                raw_keys.retain(|event| !matches!(event, KeyboardRuntimeEvent::Input { device: id, .. } if id == &device.variant_id));
            }
            if catalog_changed || attached != self.session.is_some() || self.catalog.is_none() {
                self.publish_catalog();
            }
            if self.status.as_ref() != Some(&status) {
                self.status = Some(status.clone());
                self.pending.push_back(KeyboardRuntimeEvent::CaptureChanged(status));
            }
            self.pending.extend(raw_keys);
            self.pending.extend(keys);
        }
        Ok(self.pending.drain(..self.pending.len().min(ACTOR_TURN)).collect())
    }
}

impl<P> Input<P> {
    fn publish_catalog(&mut self) {
        let mut catalog = self.raw_catalog.clone();
        // The USB/IP attachment removes the keyboard from Raw Input until the socket closes.
        if let Some((device, _)) = &self.session {
            if !catalog.iter().any(|row| row.variant_id == device.variant_id) {
                if catalog.len() == MAX_DEVICES {
                    catalog.pop();
                }
                let mut device = device.clone();
                device.index = catalog.len();
                catalog.push(device);
            }
        }
        if self.catalog.as_ref() != Some(&catalog) {
            self.pending
                .push_back(KeyboardRuntimeEvent::DevicesChanged(catalog.clone()));
            self.catalog = Some(catalog);
        }
    }
}

fn valid_bus_id(id: &str) -> bool {
    id.len() < 32
        && id.split_once('-').is_some_and(|(bus, ports)| {
            let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
            digits(bus) && ports.split('.').all(digits)
        })
}

fn parent_usb_instance(path: &str) -> Option<String> {
    let iface = path.strip_prefix(r"\\?\").or_else(|| path.strip_prefix(r"\??\"))?;
    let (instance, _) = iface.split_once("#{")?;
    let instance: Vec<_> = instance.replace('#', "\\").encode_utf16().chain(Some(0)).collect();
    let mut node = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, instance.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
        return None;
    }
    for _ in 0..8 {
        let mut id = [0; MAX_DEVICE_ID_LEN as usize];
        if unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), MAX_DEVICE_ID_LEN, 0) } != CR_SUCCESS {
            break;
        }
        let length = id.iter().position(|&unit| unit == 0)?;
        let id = String::from_utf16(&id[..length]).ok()?.to_ascii_uppercase();
        if id.starts_with("USB\\VID_")
            && id
                .rsplit_once('\\')
                .is_some_and(|(hardware, _)| !hardware.contains("&MI_"))
        {
            return Some(id);
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            break;
        }
        node = parent;
    }
    None
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UsbipdState {
    devices: Vec<UsbipdDevice>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UsbipdDevice {
    instance_id: String,
    bus_id: Option<String>,
    persisted_guid: Option<String>,
    is_forced: bool,
    #[serde(rename = "ClientIPAddress")]
    client_ip_address: Option<String>,
}

fn usbipd_state(cancelled: &dyn Fn() -> bool) -> Result<UsbipdState, String> {
    let executable = env::var_os("ProgramW6432")
        .or_else(|| env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .map(|path| path.join("usbipd-win").join("usbipd.exe"))
        .filter(|path| path.is_file())
        .ok_or("Windows keyboard capture requires usbipd-win.")?;
    let mut output = tempfile::tempfile().map_err(|error| error.to_string())?;
    let writable = output.try_clone().map_err(|error| error.to_string())?;
    let mut child = Command::new(executable)
        .arg("state")
        .stdin(Stdio::null())
        .stdout(writable)
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("Could not query usbipd-win: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err("usbipd-win could not report its device state.".into()),
            Ok(None) if !cancelled() && Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("usbipd-win device query timed out or was cancelled.".into());
            }
        }
    }
    output.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
    let mut state = Vec::new();
    output
        .take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut state)
        .map_err(|error| error.to_string())?;
    if state.len() > MAX_STATE_BYTES {
        return Err("usbipd-win device state exceeded the allowed size.".into());
    }
    serde_json::from_slice(&state).map_err(|error| format!("Could not read usbipd-win device state: {error}"))
}
