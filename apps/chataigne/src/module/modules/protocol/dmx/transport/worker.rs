use super::*;
use crate::app::module::script_api::NativeCallbackPayload;
use golden_io::{WorkerContext, WorkerReceive};
use std::time::{Duration, Instant};

const TURN: usize = 8;
const RECEIVE_TURN: usize = 64;
const RECEIVE_BUDGET: Duration = Duration::from_millis(2);
const RECEIVE_WAIT: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum StopReason {
    Cancelled,
    Interrupted,
}

pub(super) trait Endpoint: Send + 'static {
    fn send(&mut self, frame: &DmxFrame) -> Result<(), String>;
    fn receive(&mut self) -> Result<ReceivePoll, String>;
    fn command_at(&self) -> Option<Instant> {
        None
    }
    fn command_at_for(&self, _universe: u16) -> Option<Instant> {
        self.command_at()
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn service(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn shutdown(&mut self, _reason: StopReason) {}
}
impl Endpoint for native::WorkerEndpoint {
    fn send(&mut self, frame: &DmxFrame) -> Result<(), String> {
        self.send(frame)
    }
    fn receive(&mut self) -> Result<ReceivePoll, String> {
        self.receive()
    }
    fn command_at_for(&self, universe: u16) -> Option<Instant> {
        self.command_at(universe)
    }
    fn deadline(&self) -> Option<Instant> {
        self.deadline()
    }
    fn service(&mut self) -> Result<(), String> {
        self.service()
    }
    fn shutdown(&mut self, reason: StopReason) {
        self.shutdown(reason);
    }
}
struct Session<E: Endpoint> {
    endpoint: E,
    output: OutputSessions,
    reason: StopReason,
}
impl<E: Endpoint> Drop for Session<E> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.reason = StopReason::Interrupted;
        }
        if self.reason == StopReason::Interrupted {
            for (_, session) in self.output.iter() {
                session.suspend();
            }
        }
        self.endpoint.shutdown(self.reason);
    }
}
struct Running(Arc<Shared>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.ready.store(false, Ordering::Release);
        self.0.running.store(false, Ordering::Release);
        self.0.wake.notify();
    }
}
pub(super) fn run<E: Endpoint>(
    ctx: WorkerContext<Output, ()>,
    config: DmxTransportConfig,
    shared: Arc<Shared>,
    input: PayloadPool,
    source: golden_io::RevisionGuard,
    output: OutputSessions,
    open: impl FnOnce(&DmxTransportConfig) -> Result<E, String>,
) {
    let running = Running(shared.clone());
    let endpoint = match open(&config) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            shared.publish_status(DmxWorkerEvent::Error(diagnostic(error)));
            return;
        }
    };
    let mut session = Session {
        endpoint,
        output,
        reason: StopReason::Cancelled,
    };
    // Publish termination before shutdown/destruction can block, retaining the
    // original worker slot through both. Setup failure is guarded as well.
    let _running = running;
    if ctx.cancellation().is_cancelled() {
        return;
    }
    shared.ready.store(true, Ordering::Release);
    shared.publish_status(DmxWorkerEvent::Ready);
    let mut commands = std::collections::VecDeque::<Output>::with_capacity(TURN);
    let mut pressured = false;
    let mut invalid_reported = false;
    let mut stale_universes = std::collections::BTreeSet::new();
    while !ctx.cancellation().is_cancelled() {
        let remaining = TURN - commands.len();
        if remaining != 0 {
            let mut admitted = Vec::with_capacity(remaining);
            ctx.drain_commands(&mut admitted, NonZeroUsize::new(remaining).unwrap());
            commands.extend(admitted);
        }
        while let Some(command) = commands.front() {
            if ctx.cancellation().is_cancelled() {
                return;
            }
            if !command.is_live() {
                commands.pop_front().unwrap().reject();
                continue;
            }
            if session
                .endpoint
                .command_at_for(command.intent.universe())
                .is_some_and(|deadline| Instant::now() < deadline)
            {
                break;
            }
            let command = commands.pop_front().unwrap();
            let result = (|| {
                let output = session
                    .output
                    .get(command.intent.universe())
                    .ok_or("DMX universe was retired")?;
                let updated;
                let frame = match &*command.intent {
                    Intent::Frame(frame) => {
                        output.finish_initial_look();
                        frame
                    }
                    Intent::Priority { value, .. } => {
                        let Some(frame) = output.frame_with_priority(*value, Instant::now())? else {
                            return Ok(false);
                        };
                        updated = frame;
                        &updated
                    }
                };
                session.endpoint.send(frame)?;
                output.confirm(frame, Instant::now());
                Ok(true)
            })();
            let error = result.as_ref().err().cloned();
            command.complete(result);
            if let Some(error) = error {
                session.reason = StopReason::Interrupted;
                shared.publish_status(DmxWorkerEvent::Error(diagnostic(error)));
                return;
            }
        }
        if ctx.cancellation().is_cancelled() {
            return;
        }
        if let Err(error) = session.endpoint.service() {
            session.reason = StopReason::Interrupted;
            shared.publish_status(DmxWorkerEvent::Error(diagnostic(error)));
            return;
        }
        let mut receive_may_have_more = false;
        if config.receive_enabled {
            let receive_started = Instant::now();
            for _ in 0..RECEIVE_TURN {
                if ctx.cancellation().is_cancelled() {
                    return;
                }
                match session.endpoint.receive() {
                    Ok(ReceivePoll::Empty) => {
                        receive_may_have_more = false;
                        break;
                    }
                    Ok(ReceivePoll::Ignored) => {}
                    Ok(ReceivePoll::Invalid(message)) => {
                        // An untrusted sender cannot fill the status mailbox or force reconnects.
                        if !invalid_reported {
                            shared.publish_status(DmxWorkerEvent::Warning(message.into()));
                            invalid_reported = true;
                        }
                    }
                    Ok(ReceivePoll::Frame(frame)) => {
                        let was_healthy = stale_universes.is_empty();
                        if frame.metadata.stale {
                            stale_universes.insert(frame.universe);
                        } else {
                            stale_universes.remove(&frame.universe);
                        }
                        if was_healthy != stale_universes.is_empty() {
                            shared.publish_status(if !stale_universes.is_empty() {
                                DmxWorkerEvent::InputLost
                            } else {
                                DmxWorkerEvent::InputRecovered
                            });
                        }
                        match prepare_input(frame, &config, source.clone(), &input) {
                            Ok(frame) => {
                                let mut latest = shared.latest.lock().unwrap_or_else(|poison| poison.into_inner());
                                if let Some(previous) =
                                    latest.iter_mut().find(|queued| queued.universe == frame.universe)
                                {
                                    *previous = frame;
                                    shared.replaced.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    latest.push_back(frame);
                                }
                                drop(latest);
                                shared.wake.notify();
                                pressured = false;
                            }
                            Err(error) => {
                                shared.replaced.fetch_add(1, Ordering::Relaxed);
                                if !pressured {
                                    shared.publish_status(DmxWorkerEvent::Warning(diagnostic(error)));
                                    pressured = true;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        session.reason = StopReason::Interrupted;
                        shared.publish_status(DmxWorkerEvent::Error(diagnostic(error)));
                        return;
                    }
                }
                receive_may_have_more = true;
                if receive_started.elapsed() >= RECEIVE_BUDGET {
                    break;
                }
            }
        }
        let wait = if receive_may_have_more {
            Duration::ZERO
        } else if !config.receive_enabled {
            Duration::from_secs(60)
        } else {
            RECEIVE_WAIT
        };
        let mut deadline = Instant::now() + wait;
        if let Some(output_deadline) = session.endpoint.deadline() {
            deadline = deadline.min(output_deadline);
        }
        if let Some(command) = commands.front() {
            if let Some(command_at) = session.endpoint.command_at_for(command.intent.universe()) {
                deadline = deadline.min(command_at);
            }
            // Keep this bounded FIFO prefix and its original receipt/source leases intact.
            // Do not dequeue more work merely to wait for the protocol's send clock.
            ctx.cancellation()
                .wait(deadline.saturating_duration_since(Instant::now()));
            continue;
        }
        match ctx.receive_until(deadline) {
            WorkerReceive::Command(command) => commands.push_back(command),
            WorkerReceive::Deadline => {}
            WorkerReceive::Disconnected => break,
        }
    }
}
fn prepare_input(
    frame: InputFrame,
    config: &DmxTransportConfig,
    source: golden_io::RevisionGuard,
    input: &PayloadPool,
) -> Result<RetainedPayload<ReceivedFrame>, String> {
    if !config.universes().any(|universe| universe == frame.universe)
        || frame.slots.len() > DMX_SLOT_COUNT
        || frame.slots.capacity() > DMX_SLOT_COUNT
        || frame.metadata.sources.len() > input::MAX_SOURCES
        || frame
            .metadata
            .priorities
            .as_ref()
            .is_some_and(|priorities| priorities.len() > DMX_SLOT_COUNT)
    {
        return Err("DMX input exceeds its universe/source/512-slot bounds".into());
    }
    let reservation = input
        .try_reserve(FRAME_WEIGHT)
        .map_err(|_| "DMX incoming payload capacity exhausted")?;
    let mut metadata = serde_json::to_value(&frame.metadata).map_err(|error| error.to_string())?;
    metadata
        .as_object_mut()
        .unwrap()
        .insert("protocol".into(), serde_json::json!(config.protocol.label()));
    let callback = NativeCallbackPayload::prepare(
        "dmxFrameReceived",
        vec![
            serde_json::json!(frame.universe),
            serde_json::json!(&frame.slots),
            metadata,
        ],
    )?;
    reservation
        .retain(
            ReceivedFrame {
                frame,
                callback,
                source,
            },
            FRAME_WEIGHT,
        )
        .map_err(|_| "DMX incoming reservation failed".into())
}
