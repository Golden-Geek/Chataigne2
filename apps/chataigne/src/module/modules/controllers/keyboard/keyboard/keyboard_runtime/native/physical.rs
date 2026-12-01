use super::super::super::selection::{keyboard_specific_device_selected, selection_matches_keyboard};
use super::global::{global_keyboard_device, GlobalKeyboardInputRuntime, GLOBAL_KEYBOARD_VARIANT};
use super::*;
use std::{collections::VecDeque, time::Instant};

const DEVICE_SCAN_PERIOD: Duration = Duration::from_secs(1);
pub(super) const NATIVE_BATCH: usize = 256;

pub(super) struct Device<T> {
    pub description: DiscoveredKeyboardDevice,
    pub endpoint: T,
    pub dedicated: bool,
}

pub(super) trait Backend: 'static {
    type Endpoint: Eq;
    type Reader;

    fn discover(&self) -> Result<Vec<Device<Self::Endpoint>>, String>;
    fn open(&self, device: &Self::Endpoint, exclusive: bool) -> Result<Self::Reader, String>;
    fn read(&self, reader: &mut Self::Reader) -> Result<Vec<KeyboardInputEvent>, String>;
}

struct OpenDevice<T> {
    reader: T,
    exclusive: bool,
}

pub(super) struct Input<B: Backend> {
    open: Option<OpenDevice<B::Reader>>,
    backend: B,
    devices: Vec<Device<B::Endpoint>>,
    catalog: Option<Vec<DiscoveredKeyboardDevice>>,
    selection: String,
    capture: bool,
    status: Option<CaptureStatus>,
    selected_id: Option<String>,
    next_scan: Instant,
    fallback: Option<GlobalKeyboardInputRuntime>,
    pending: VecDeque<KeyboardRuntimeEvent>,
}

impl<B: Backend> Input<B> {
    pub(super) fn new(backend: B) -> Self {
        Self {
            open: None,
            backend,
            devices: Vec::new(),
            catalog: None,
            selection: String::new(),
            capture: false,
            status: None,
            selected_id: None,
            next_scan: Instant::now(),
            fallback: None,
            pending: VecDeque::new(),
        }
    }

    fn reconcile(&mut self, changed: bool) -> Result<(), String> {
        let mut devices = self.backend.discover()?;
        devices.sort_by(|a, b| a.description.variant_id.cmp(&b.description.variant_id));
        // Never grab either endpoint when the system could not distinguish them.
        let mut index = 0;
        while index < devices.len() {
            let count = devices[index..]
                .partition_point(|row| row.description.variant_id == devices[index].description.variant_id);
            if count > 1 {
                devices.drain(index..index + count);
            } else {
                devices[index].description.index = index;
                index += 1;
            }
        }
        let selected = devices
            .iter()
            .find(|row| selection_matches_keyboard(&self.selection, &row.description));
        let old = self
            .devices
            .iter()
            .find(|row| Some(&row.description.variant_id) == self.selected_id.as_ref());
        if changed || old.map(|row| &row.endpoint) != selected.map(|row| &row.endpoint) {
            self.open = None;
        }
        self.selected_id = selected.map(|row| row.description.variant_id.clone());
        let want_capture = self.capture && keyboard_specific_device_selected(&self.selection);
        let status = match selected {
            Some(row) if want_capture && row.dedicated => {
                if self.open.as_ref().is_some_and(|open| open.exclusive) {
                    CaptureStatus::Active
                } else {
                    // Release the shared reader before requesting an exclusive open.
                    self.open = None;
                    match self.backend.open(&row.endpoint, true) {
                        Ok(reader) => {
                            self.open = Some(OpenDevice {
                                reader,
                                exclusive: true,
                            });
                            CaptureStatus::Active
                        }
                        Err(error) => CaptureStatus::Unavailable(error),
                    }
                }
            }
            Some(_) if want_capture => CaptureStatus::Unavailable("This device also provides mouse input.".into()),
            _ if self.capture => capture_requires_device(),
            _ => CaptureStatus::Off,
        };
        if self.open.is_none() {
            if let Some(row) = selected {
                self.open = self.backend.open(&row.endpoint, false).ok().map(|reader| OpenDevice {
                    reader,
                    exclusive: false,
                });
            }
        }
        let mut catalog: Vec<_> = devices.iter().map(|row| row.description.clone()).collect();
        // Keep the existing system keyboard fallback on machines without usable physical devices.
        if (devices.is_empty() || self.selection == GLOBAL_KEYBOARD_VARIANT) && catalog.len() < MAX_DEVICES {
            if self.fallback.is_none() {
                self.fallback = GlobalKeyboardInputRuntime::create().ok();
            }
            if self.fallback.is_some() {
                let mut device = global_keyboard_device();
                device.index = catalog.len();
                catalog.push(device);
            }
        } else {
            self.fallback = None;
        }
        if changed || self.catalog.as_ref() != Some(&catalog) {
            self.pending
                .push_back(KeyboardRuntimeEvent::DevicesChanged(catalog.clone()));
            self.catalog = Some(catalog);
        }
        self.devices = devices;
        self.set_status(status);
        Ok(())
    }

    fn set_status(&mut self, status: CaptureStatus) {
        if self.status.as_ref() != Some(&status) {
            self.status = Some(status.clone());
            self.pending.push_back(KeyboardRuntimeEvent::CaptureChanged(status));
        }
    }
}

impl<B: Backend> Provider for Input<B> {
    fn poll(&mut self) -> Result<Vec<KeyboardRuntimeEvent>, String> {
        self.poll_configured("auto", false, &|| false)
    }

    fn release_before_reconfigure(&mut self, selection: &str, capture: bool) {
        if self.selection != selection || self.capture != capture {
            self.open = None;
        }
    }

    fn poll_configured(
        &mut self,
        selection: &str,
        capture: bool,
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<KeyboardRuntimeEvent>, String> {
        let changed = self.selection != selection || self.capture != capture;
        if changed {
            self.selection = selection.into();
            self.capture = capture;
            self.status = None;
            self.pending.clear();
        }
        if !self.pending.is_empty() {
            return Ok(self.pending.drain(..self.pending.len().min(ACTOR_TURN)).collect());
        }
        if changed || Instant::now() >= self.next_scan {
            self.next_scan = Instant::now() + DEVICE_SCAN_PERIOD;
            self.reconcile(changed)?;
        }
        if let Some(fallback) = &mut self.fallback {
            let events = fallback.poll()?;
            self.pending.extend(
                events
                    .into_iter()
                    .filter(|event| matches!(event, KeyboardRuntimeEvent::Input { .. })),
            );
        }
        if let (Some(open), Some(device)) = (&mut self.open, &self.selected_id) {
            match self.backend.read(&mut open.reader) {
                Ok(events) => self
                    .pending
                    .extend(events.into_iter().map(|event| KeyboardRuntimeEvent::Input {
                        device: device.clone(),
                        event,
                    })),
                Err(error) => {
                    if open.exclusive {
                        self.set_status(CaptureStatus::Unavailable(error));
                    }
                    self.open = None;
                    self.next_scan = Instant::now() + DEVICE_SCAN_PERIOD;
                }
            }
        }
        Ok(self.pending.drain(..self.pending.len().min(ACTOR_TURN)).collect())
    }
}
