use super::frame::{DMX_SLOT_COUNT, DmxFrame};
use golden_io::{
    BoundedWorker, PayloadPool, RetainedPayload, RetirementPool, RevisionSource, WorkerLimits, WorkerNotifier,
};
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
mod continuity;
mod input;
mod native;
mod output;
mod receipts;
mod status;
#[cfg(test)]
mod tests;
mod types;
mod usb;
mod worker;
#[cfg(test)]
pub(crate) use continuity::OutputContinuity;
pub(super) use continuity::UniverseContinuity;
use continuity::{OutputSession, OutputSessions};
use receipts::{Intent, Output};
pub(crate) use receipts::{SendReceipt, SendStatus};
pub(crate) use types::*;

const WORKER_COMMAND_CAPACITY: usize = 64;
const NATIVE_LIFETIME_CAPACITY: usize = 16;
const FRAME_WEIGHT: usize = 16 * 1024;
struct Shared {
    latest: Mutex<VecDeque<RetainedPayload<ReceivedFrame>>>,
    replaced: AtomicU64,
    ready: AtomicBool,
    running: AtomicBool,
    status: Mutex<status::Status>,
    wake: WorkerNotifier,
}
pub(crate) struct DmxTransportHandle {
    worker: BoundedWorker<Output, ()>,
    shared: Arc<Shared>,
    output: PayloadPool,
    config: DmxTransportConfig,
    source: Option<RevisionSource>,
    sessions: OutputSessions,
}
fn lifetimes() -> &'static RetirementPool {
    static POOL: OnceLock<RetirementPool> = OnceLock::new();
    POOL.get_or_init(|| RetirementPool::new(NonZeroUsize::new(NATIVE_LIFETIME_CAPACITY).unwrap()))
}
fn payloads(incoming: bool) -> Result<PayloadPool, String> {
    static INPUT: OnceLock<Result<PayloadPool, String>> = OnceLock::new();
    static OUTPUT: OnceLock<Result<PayloadPool, String>> = OnceLock::new();
    let pool = if incoming { &INPUT } else { &OUTPUT };
    pool.get_or_init(|| {
        PayloadPool::new(if incoming { "dmx-input" } else { "dmx-output" }, 512, 8 * 1024 * 1024)
            .map_err(|error| error.to_string())
    })
    .clone()
}
impl DmxTransportHandle {
    #[cfg(test)]
    pub(crate) fn spawn(config: DmxTransportConfig, wake: WorkerNotifier) -> Result<Self, String> {
        Self::spawn_with_continuity(config, wake, &mut OutputContinuity::default())
    }
    #[cfg(test)]
    pub(crate) fn spawn_with_continuity(
        config: DmxTransportConfig,
        wake: WorkerNotifier,
        continuity: &mut OutputContinuity,
    ) -> Result<Self, String> {
        Self::spawn_native(config.clone(), wake, continuity.claim(&config).into())
    }

    pub(super) fn spawn_universes(
        config: DmxTransportConfig,
        wake: WorkerNotifier,
        continuity: &mut UniverseContinuity,
    ) -> Result<Self, String> {
        validate_config(&config)?;
        let sessions = continuity.claim(&config);
        Self::spawn_native(config, wake, sessions)
    }

    fn spawn_native(
        config: DmxTransportConfig,
        wake: WorkerNotifier,
        sessions: OutputSessions,
    ) -> Result<Self, String> {
        let endpoint = sessions.clone();
        if config.usb.is_some() {
            let session = endpoint.get(config.universe).expect("configured USB universe").clone();
            return Self::spawn_using_session(
                config,
                wake,
                lifetimes(),
                payloads(false)?,
                payloads(true)?,
                sessions,
                move |config| usb::UsbEndpoint::open(config, session),
            );
        }
        Self::spawn_using_session(
            config,
            wake,
            lifetimes(),
            payloads(false)?,
            payloads(true)?,
            sessions,
            move |config| native::WorkerEndpoint::open(config, endpoint),
        )
    }
    #[cfg(test)]
    fn spawn_using<E: worker::Endpoint>(
        config: DmxTransportConfig,
        wake: WorkerNotifier,
        lifetimes: &RetirementPool,
        output: PayloadPool,
        input: PayloadPool,
        open: impl FnOnce(&DmxTransportConfig) -> Result<E, String> + Send + 'static,
    ) -> Result<Self, String> {
        let session = OutputContinuity::default().claim(&config);
        Self::spawn_using_session(config, wake, lifetimes, output, input, session, open)
    }
    fn spawn_using_session<E: worker::Endpoint>(
        config: DmxTransportConfig,
        wake: WorkerNotifier,
        lifetimes: &RetirementPool,
        output: PayloadPool,
        input: PayloadPool,
        sessions: impl Into<OutputSessions>,
        open: impl FnOnce(&DmxTransportConfig) -> Result<E, String> + Send + 'static,
    ) -> Result<Self, String> {
        validate_config(&config)?;
        let sessions = sessions.into();
        let shared = Arc::new(Shared {
            latest: Mutex::new(VecDeque::new()),
            replaced: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            running: AtomicBool::new(true),
            status: Mutex::new(status::Status::default()),
            wake: wake.clone(),
        });
        let source = RevisionSource::default();
        let guard = source.reader().guard_at(0);
        let state = shared.clone();
        let native = config.clone();
        let native_sessions = sessions.clone();
        let worker = BoundedWorker::spawn_notified(
            "dmx-transport",
            lifetimes,
            WorkerLimits {
                command_items: WORKER_COMMAND_CAPACITY,
                command_weight: WORKER_COMMAND_CAPACITY * FRAME_WEIGHT,
                event_items: 1,
                event_weight: 1,
            },
            wake,
            move |ctx| worker::run(ctx, native, state, input, guard, native_sessions, open),
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            worker,
            shared,
            output,
            config,
            source: Some(source),
            sessions,
        })
    }
    pub(super) fn initial_look_universe(&self) -> Option<u16> {
        if !self.config.can_send() || !self.is_ready() {
            return None;
        }
        self.config.universes().find(|&universe| {
            self.sessions
                .get(universe)
                .is_some_and(|session| session.needs_initial_look())
        })
    }
    pub(super) fn finish_initial_look(&self, universe: u16) {
        if let Some(session) = self.sessions.get(universe) {
            session.finish_initial_look();
        }
    }
    #[cfg(test)]
    pub(crate) fn send(&self, frame: DmxFrame) -> Result<SendReceipt, String> {
        self.send_inner(frame, None)
    }
    pub(super) fn send_prepared(
        &self,
        frame: DmxFrame,
        source: RetainedPayload<super::outgoing::Prepared>,
    ) -> Result<SendReceipt, String> {
        self.send_inner(frame, Some(source))
    }
    fn send_inner(
        &self,
        frame: DmxFrame,
        source: Option<RetainedPayload<super::outgoing::Prepared>>,
    ) -> Result<SendReceipt, String> {
        validate_frame(&frame, self.config.protocol)?;
        if self.sessions.get(frame.universe).is_none() {
            return Err("DMX frame targets an unconfigured universe".into());
        }
        self.admit(Intent::Frame(frame), source)
    }
    pub(super) fn send_priority(
        &self,
        universe: u16,
        priority: u8,
        source: RetainedPayload<super::outgoing::Prepared>,
    ) -> Result<SendReceipt, String> {
        if priority > 200 {
            return Err("DMX priority exceeds 200".into());
        }
        self.admit(
            Intent::Priority {
                universe,
                value: priority,
            },
            Some(source),
        )
    }
    fn admit(
        &self,
        intent: Intent,
        source: Option<RetainedPayload<super::outgoing::Prepared>>,
    ) -> Result<SendReceipt, String> {
        let initializes = matches!(intent, Intent::Frame(_)).then(|| intent.universe());
        if !self.is_ready() {
            return Err("DMX endpoint is opening or stopped; frame was not admitted".into());
        }
        let intent = self
            .output
            .try_retain(intent, FRAME_WEIGHT)
            .map_err(|_| "DMX output payload capacity exhausted")?;
        let (output, receipt) = Output::new(intent, source, self.shared.wake.clone());
        self.worker
            .send_weighted(output, FRAME_WEIGHT)
            .map_err(|error| match error {
                golden_io::PendingSendError::Full(output) => {
                    output.unadmitted();
                    "DMX output queue is full (64 frames)"
                }
                golden_io::PendingSendError::Disconnected(output) => {
                    output.unadmitted();
                    "DMX worker is not running"
                }
            })?;
        if let Some(universe) = initializes {
            self.finish_initial_look(universe);
        }
        Ok(receipt)
    }
    pub(super) fn source_guard(&self) -> Option<golden_io::RevisionGuard> {
        Some(self.source.as_ref()?.reader().guard_at(0))
    }
    pub(crate) fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire) && self.is_running()
    }
    pub(crate) fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }
    pub(crate) fn has_frame(&self) -> bool {
        !self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty()
    }
    pub(crate) fn has_pending(&self) -> bool {
        self.has_frame()
            || self
                .shared
                .status
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .has_pending()
            || self.worker.has_pending()
            || !self.is_running()
    }
    pub(crate) fn take_status(&self) -> Option<DmxWorkerEvent> {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
    pub(crate) fn take_frame(&self) -> Option<RetainedPayload<ReceivedFrame>> {
        self.shared
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pop_front()
    }
    #[cfg(test)]
    pub(crate) fn take_latest_event(&self) -> Option<DmxWorkerEvent> {
        self.take_status()
            .or_else(|| self.take_frame().map(DmxWorkerEvent::Frame))
    }
    pub(crate) fn take_replaced_frames(&self) -> u64 {
        self.shared.replaced.swap(0, Ordering::AcqRel)
    }
    pub(crate) fn stop(&mut self) {
        self.source = None;
        self.shared.ready.store(false, Ordering::Release);
        self.worker.cancel();
    }
}
impl Drop for DmxTransportHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn validate_config(config: &DmxTransportConfig) -> Result<(), String> {
    let mut universes = std::collections::BTreeSet::new();
    if config.extra_universes.len() >= super::universes::MAX_UNIVERSES
        || config
            .universes()
            .any(|number| !(1..=config.protocol.maximum_universe()).contains(&number) || !universes.insert(number))
    {
        return Err("DMX configured universes must be unique and within the transport range".into());
    }
    if let Some(usb) = &config.usb {
        return if config.protocol == DmxProtocol::Usb && (!config.receive_enabled || usb.can_receive()) {
            Ok(())
        } else {
            Err("Invalid USB DMX configuration".into())
        };
    }
    if config.protocol == DmxProtocol::Usb {
        return Err("USB DMX needs a device".into());
    }
    if config.receive_enabled && config.listen_port == 0 {
        return Err("DMX input port must be non-zero".into());
    }
    if config.protocol == DmxProtocol::ArtNet && config.destination.is_none() {
        return Err("Art-Net output requires a destination address".into());
    }
    Ok(())
}
fn validate_frame(frame: &DmxFrame, protocol: DmxProtocol) -> Result<(), String> {
    if frame.universe == 0
        || frame.universe > protocol.maximum_universe()
        || frame.priority > 200
        || frame.slots.len() > DMX_SLOT_COUNT
        || frame.slots.capacity() > DMX_SLOT_COUNT
    {
        return Err("DMX frame exceeds its universe/priority/512-slot storage bounds".into());
    }
    Ok(())
}
fn diagnostic(message: String) -> String {
    let mut end = message.len().min(1024);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}
