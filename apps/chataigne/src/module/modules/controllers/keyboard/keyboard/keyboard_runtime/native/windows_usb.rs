use super::super::super::selection::{
    keyboard_specific_device_selected, selected_keyboard_device, selection_matches_keyboard,
};
use super::windows_device::capture_instance;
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
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

mod protocol;
mod share;
use protocol::{AttachError, Keyboard};

const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_STATE_BYTES: usize = 512 * 1024;

pub(super) struct Input<P> {
    raw: P,
    raw_catalog: Vec<DiscoveredKeyboardDevice>,
    catalog: Option<Vec<DiscoveredKeyboardDevice>>,
    pending: VecDeque<KeyboardRuntimeEvent>,
    selection: String,
    capture: bool,
    session: Option<Session>,
    share: Option<(DiscoveredKeyboardDevice, share::Lease)>,
    capture_error: Option<String>,
    recovery: Option<Recovery>,
    status: Option<CaptureStatus>,
    retry_at: Instant,
}

struct Session {
    device: DiscoveredKeyboardDevice,
    instance: String,
    keyboard: Keyboard,
}

struct Recovery {
    instance: String,
    error: String,
    was_absent: bool,
}

impl Recovery {
    fn observe_presence(&mut self, present: bool) -> bool {
        self.was_absent |= !present;
        self.was_absent && present
    }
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
            capture_error: None,
            recovery: None,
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
        if let Some(error) = &self.capture_error {
            return (CaptureStatus::Unavailable(error.clone()), Vec::new());
        }
        if let Some((_, lease)) = &self.share {
            match lease.ready() {
                Ok(true) => {}
                Ok(false) => return (waiting_for_approval(), Vec::new()),
                Err(error) => {
                    self.reject_capture(error.clone());
                    return (CaptureStatus::Unavailable(error), Vec::new());
                }
            }
        }
        if let Some(session) = &mut self.session {
            match session.keyboard.poll() {
                Ok(events) => {
                    return (
                        CaptureStatus::Active,
                        events
                            .into_iter()
                            .map(|event| KeyboardRuntimeEvent::Input {
                                device: session.device.variant_id.clone(),
                                event,
                            })
                            .collect(),
                    )
                }
                Err(error) => {
                    self.recovery = Some(Recovery {
                        instance: std::mem::take(&mut session.instance),
                        error: format!("{error} Reconnect the keyboard or toggle Capture Keyboard to retry."),
                        was_absent: false,
                    });
                    self.session = None;
                    self.retry_at = Instant::now() + RETRY_DELAY;
                }
            }
        }
        if let Some(recovery) = &mut self.recovery {
            // Raw Input drops the device during every USB/IP handoff. Only a physical
            // absence reported by usbipd-win can authorize a new automatic attachment.
            let mut can_restart = false;
            if Instant::now() >= self.retry_at {
                self.retry_at = Instant::now() + RETRY_DELAY;
                if let Ok(state) = usbipd_state(cancelled) {
                    can_restart = recovery.observe_presence(state.devices.iter().any(|device| {
                        device.instance_id.eq_ignore_ascii_case(&recovery.instance) && device.bus_id.is_some()
                    }));
                }
            }
            if !can_restart {
                return (CaptureStatus::Unavailable(recovery.error.clone()), Vec::new());
            }
            self.recovery = None;
            self.retry_at = Instant::now();
        }
        if Instant::now() < self.retry_at {
            return (self.status.clone().unwrap_or_default(), Vec::new());
        }
        let Some(device) = selected_keyboard_device(&self.selection, &self.raw_catalog) else {
            return (
                CaptureStatus::Unavailable("Waiting for the selected USB keyboard.".into()),
                Vec::new(),
            );
        };
        let result = self.open_selected(device, cancelled);
        self.retry_at = Instant::now() + RETRY_DELAY;
        match result {
            Ok(Some(session)) => {
                self.session = Some(session);
                (CaptureStatus::Active, Vec::new())
            }
            Ok(None) => (waiting_for_approval(), Vec::new()),
            Err(error) => (CaptureStatus::Unavailable(error), Vec::new()),
        }
    }

    fn open_selected(
        &mut self,
        selected: DiscoveredKeyboardDevice,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Session>, String> {
        let instance =
            capture_instance(&selected.variant_id).inspect_err(|error| self.reject_capture(error.clone()))?;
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
            return match Keyboard::attach(bus, &instance, cancelled) {
                Ok(keyboard) => Ok(Some(Session {
                    device: selected,
                    instance,
                    keyboard,
                })),
                Err(AttachError::Connect(error)) => Err(error),
                Err(AttachError::Setup(error)) => {
                    let error = format!("{error} Toggle Capture Keyboard to retry.");
                    self.reject_capture(error.clone());
                    Err(error)
                }
            };
        }
        if self.share.is_some() {
            return Err("Waiting for usbipd-win to report the temporary USB keyboard share.".into());
        }
        match share::Lease::start(&instance, bus) {
            Ok(lease) => {
                self.share = lease.map(|lease| (selected, lease));
                Ok(None)
            }
            Err(error) => {
                self.reject_capture(error.clone());
                Err(error)
            }
        }
    }

    fn reject_capture(&mut self, error: String) {
        self.session = None;
        self.share = None;
        self.capture_error = Some(error);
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
        if !self
            .session
            .as_ref()
            .is_some_and(|session| still_selected(&session.device))
        {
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
            self.capture_error = None;
            self.recovery = None;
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
            if let Some(Session { device, .. }) = &self.session {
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
        if let Some(Session { device, .. }) = &self.session {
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

#[cfg(test)]
mod tests;
