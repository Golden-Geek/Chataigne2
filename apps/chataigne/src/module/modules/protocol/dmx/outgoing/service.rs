use super::*;
use golden_core::events::EventKind;

impl DmxModule {
    fn authored_frame_target(&self) -> Option<(u16, bool)> {
        let transport = self.transport.as_ref().filter(|transport| transport.is_ready())?;
        let config = self.last_transport_config.as_ref().filter(|config| config.can_send())?;
        if let Some(universe) = config.universes().find(|number| self.dirty_channels.contains(number)) {
            return Some((universe, true));
        }
        transport.initial_look_universe().map(|universe| (universe, false))
    }

    pub(in super::super) fn initial_output_needs_snapshot(&self) -> bool {
        self.authored_frame_target().is_some() && self.outgoing.retry_at.is_none_or(|at| Instant::now() >= at)
    }

    pub(in super::super) fn service_initial_output(&mut self, ctx: &mut ProcessCtx) {
        if !self.initial_output_needs_snapshot() {
            return;
        }
        let Some((universe, dirty)) = self.authored_frame_target() else {
            return;
        };
        if self
            .outgoing
            .pending
            .iter()
            .any(|pending| pending.source.universe == universe && pending.source.is_live())
        {
            // Wait for current intent to admit or reject. Its native admission consumes
            // initialization; receipts from a retired lifetime cannot consume this one.
            return;
        }
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            self.request_service();
            return;
        };
        let transport = self.transport.as_ref().unwrap();
        let Some(group) = universes::group_id(&snapshot, self.id(), universe) else {
            self.request_service();
            return;
        };
        let Some(slots) = universes::read_levels(&snapshot, group) else {
            self.set_transport_warning(ctx, "DMX initial output channels are unavailable");
            transport.finish_initial_look(universe);
            self.dirty_channels.remove(&universe);
            return;
        };
        if !dirty && slots.iter().all(|&level| level == 0) {
            transport.finish_initial_look(universe);
            if transport.initial_look_universe().is_some() {
                self.request_service();
            }
            return;
        }
        let result = (|| {
            let snapshot = snapshot.try_lease().map_err(|error| error.to_string())?;
            let producer = ctx.node_waker().map_err(|error| error.to_string())?;
            self.capture_output(ctx, Input::Property(slots), snapshot, producer, ctx.time, universe)
        })();
        match result {
            Ok(()) => {
                self.dirty_channels.remove(&universe);
                self.transport.as_ref().unwrap().finish_initial_look(universe);
            }
            Err(error) => {
                self.set_transport_warning(ctx, &error);
                let delay = Duration::from_millis(250);
                self.outgoing.retry_at = Some(Instant::now() + delay);
                if let Some(wake) = &self.wake {
                    wake.later(delay);
                }
            }
        }
    }

    pub(super) fn capture_output(
        &mut self,
        ctx: &ProcessCtx,
        input: Input,
        snapshot: RetainedPayload<ProcessTreeSnapshot>,
        producer: NodeWaker,
        time: EngineTime,
        target: u16,
    ) -> Result<(), String> {
        if !self.node_data().effective_enabled || self.outgoing.pending.len() + self.pending_sends.len() >= LIMIT {
            return Err("DMX module is disabled or its 64 pending outputs are occupied".into());
        }
        let transport = self
            .transport
            .as_ref()
            .filter(|transport| transport.is_ready())
            .ok_or("DMX endpoint is opening or stopped; request was not admitted")?;
        let config = self
            .last_transport_config
            .as_ref()
            .ok_or("DMX endpoint configuration is absent")?;
        if !config.can_send() {
            return Err("USB DMX is configured for input".into());
        }
        let session = transport.source_guard().ok_or("DMX session retired")?;
        let key = Key::capture(&snapshot, self.id()).ok_or("DMX source configuration is absent")?;
        let parameters = snapshot
            .find_child_by_decl_id(self.id(), "parameters")
            .ok_or("Missing DMX parameters")?;
        let universe = if target == 0 { config.universe } else { target };
        if !config.universes().any(|number| number == universe) {
            return Err(format!("DMX universe {universe} is not configured"));
        }
        let output_id = universes::group_id(&snapshot, self.id(), universe).ok_or("Missing DMX channel group")?;
        let output = (
            output_id,
            snapshot
                .subtree_revision(output_id)
                .ok_or("Missing DMX output revision")?,
        );
        let int = |name| {
            snapshot.find_child_by_decl_id(parameters, name).and_then(|id| {
                match snapshot.node(id)?.param_value.as_ref()? {
                    ParamValue::Int(value) => Some(*value),
                    _ => None,
                }
            })
        };
        let priority = if config.protocol != DmxProtocol::Sacn {
            Some(100)
        } else if matches!(input, Input::Channel { .. }) && ctx.current_event().is_some() {
            // Inbox snapshots and bound handles contain the latest state. The first
            // later priority occurrence owns the value in effect for this frame.
            ctx.events
                .iter()
                .find_map(|event| match &event.kind {
                    EventKind::ParamChanged {
                        param,
                        old_value: ParamValue::Int(value),
                        ..
                    } if *param == self.priority.id() && event.time > time => Some(*value),
                    _ => None,
                })
                .or_else(|| int("priority"))
        } else {
            int("priority")
        }
        .and_then(|value| u8::try_from(value).ok())
        .ok_or("Invalid DMX priority")?;
        if priority > 200 {
            return Err("DMX priority is outside 0..=200".into());
        }
        let scratch = match &input {
            Input::Command(invocation) => 3 * invocation.override_weight,
            _ => 0,
        };
        let weight = WEIGHT + scratch;
        let reservation = pool(false)?
            .try_reserve(weight)
            .map_err(|_| "DMX invocation item/byte capacity exhausted")?;
        let source = reservation
            .retain(
                Source {
                    input,
                    snapshot,
                    producer,
                    session,
                    module: self.id(),
                    key,
                    time,
                    output,
                    universe,
                    priority,
                },
                weight,
            )
            .map_err(|_| "DMX invocation reservation failed")?;
        let index = self
            .outgoing
            .pending
            .partition_point(|pending| pending.source.time <= time);
        self.outgoing.pending.insert(
            index,
            Pending {
                source,
                preparation: None,
                ready: None,
            },
        );
        self.request_service();
        Ok(())
    }

    pub(in super::super) fn capture_script_output(
        &mut self,
        ctx: &mut ProcessCtx,
        method: &str,
        args: &[ParamValue],
    ) -> Option<Result<(), String>> {
        let method = DMX_SCRIPT_METHODS
            .iter()
            .copied()
            .find(|candidate| *candidate == method)?;
        Some((|| {
            let universe = decode::script_universe(method, args)?;
            let args = ctx.capture_script_args(args).map_err(str::to_owned)?;
            if args.retained_bytes() > 64 * 1024 {
                return Err("DMX scripts accept at most 64 KiB retained input".into());
            }
            let snapshot = ctx
                .tree_snapshot_arc()
                .ok_or("Missing DMX script snapshot")?
                .try_lease()
                .map_err(|error| error.to_string())?;
            let producer = ctx.node_waker().map_err(|error| error.to_string())?;
            self.capture_output(
                ctx,
                Input::Script { method, args },
                snapshot,
                producer,
                ctx.time,
                universe,
            )
        })())
    }

    pub(in super::super) fn capture_channel_change(
        &mut self,
        ctx: &mut ProcessCtx,
        universe: u16,
        channel: u16,
    ) -> Result<(), String> {
        let Some(event) = ctx.current_event() else {
            return Ok(());
        };
        let EventKind::ParamChanged {
            new_value: ParamValue::Int(level),
            source,
            ..
        } = &event.kind
        else {
            return Ok(());
        };
        if *source == Some(self.id())
            || !self.node_data().effective_enabled
            || (self.protocol() == DmxProtocol::Usb && self.usb_receiving())
            || !self
                .active_universes
                .as_ref()
                .is_ok_and(|numbers| numbers.contains(&universe))
        {
            return Ok(());
        }
        let time = event.time;
        let level = u8::try_from(*level).map_err(|_| "DMX channel level exceeds 0..=255")?;
        let snapshot = ctx
            .tree_snapshot_arc()
            .ok_or("Missing DMX property snapshot")?
            .try_lease()
            .map_err(|error| error.to_string())?;
        let producer = ctx.node_waker().map_err(|error| error.to_string())?;
        self.outgoing.projection.remove(&universe);
        let result = self.capture_output(
            ctx,
            Input::Channel { channel, level },
            snapshot,
            producer,
            time,
            universe,
        );
        if result.is_err() {
            self.dirty_channels.insert(universe);
            self.request_service();
        }
        result
    }

    pub(in super::super) fn capture_priority_output(&mut self, ctx: &mut ProcessCtx) -> Result<(), String> {
        let Some(event) = ctx.current_event() else {
            return Ok(());
        };
        let EventKind::ParamChanged {
            new_value: ParamValue::Int(value),
            old_value: ParamValue::Int(previous),
            ..
        } = &event.kind
        else {
            return Ok(());
        };
        let priority = u8::try_from(*value)
            .ok()
            .filter(|value| *value <= 200)
            .ok_or("DMX priority must be between 0 and 200")?;
        let previous = u8::try_from(*previous)
            .ok()
            .filter(|value| *value <= 200)
            .ok_or("DMX previous priority must be between 0 and 200")?;
        self.continuity.set_priority(priority);
        // An unopened endpoint will obtain the current authored priority when it
        // claims recovery state. No command or failed channel frame is replayed.
        if !self.node_data().effective_enabled || !self.transport.as_ref().is_some_and(DmxTransportHandle::is_ready) {
            return Ok(());
        }
        let time = event.time;
        let snapshot = ctx
            .tree_snapshot_arc()
            .ok_or("Missing DMX priority snapshot")?
            .try_lease()
            .map_err(|error| error.to_string())?;
        let producer = ctx.node_waker().map_err(|error| error.to_string())?;
        let universes: Vec<_> = self
            .last_transport_config
            .as_ref()
            .into_iter()
            .flat_map(DmxTransportConfig::universes)
            .collect();
        if self.outgoing.pending.len() + self.pending_sends.len() + universes.len() > LIMIT {
            return Err("DMX priority change exceeds the pending output capacity".into());
        }
        for universe in universes {
            self.capture_output(
                ctx,
                Input::Priority {
                    value: priority,
                    previous,
                },
                snapshot.clone(),
                producer.clone(),
                time,
                universe,
            )?;
        }
        Ok(())
    }

    pub(in super::super) fn service_output(&mut self, ctx: &mut ProcessCtx) {
        if self.outgoing.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.outgoing.retry_at = None;
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            return;
        };
        for _ in 0..8 {
            let Some(mut pending) = self.outgoing.pending.pop_front() else {
                break;
            };
            if let Some(reason) = pending.source.rejection(&snapshot) {
                self.set_transport_warning(ctx, reason);
                golden_core::logerror!(reason);
                continue;
            }
            if pending.ready.is_none() {
                if pending.preparation.is_none() {
                    let Some(wake) = &self.wake else {
                        return;
                    };
                    match Preparation::start(pending.source.clone(), wake.notifier.clone()) {
                        Ok(preparation) => {
                            pending.preparation = Some(preparation);
                            self.outgoing.pending.push_front(pending);
                            // Allow inbox stabilization to capture earlier command
                            // and property occurrences before applying any result.
                            return;
                        }
                        Err(_) => {
                            self.outgoing.pending.push_front(pending);
                            self.outgoing.retry_at = Some(Instant::now() + Duration::from_millis(250));
                            wake.later(Duration::from_millis(250));
                            return;
                        }
                    }
                }
                match pending.preparation.as_ref().unwrap().take() {
                    Some(Ok(ready)) => pending.ready = Some(ready),
                    Some(Err(error)) => {
                        self.set_transport_warning(ctx, &error);
                        golden_core::logerror!(error);
                        continue;
                    }
                    None => {
                        self.outgoing.pending.push_front(pending);
                        return;
                    }
                }
            }
            let ready = pending.ready.as_ref().unwrap();
            let source = &ready.source;
            // Command inbox capture can follow later authored edits. Its original
            // timestamp orders it before those controls; their old value supplies
            // the metadata at that occurrence without cloning a snapshot overlay.
            let priority = if matches!(source.input, Input::Command(_)) {
                self.outgoing
                    .pending
                    .iter()
                    .find_map(|pending| match pending.source.input {
                        Input::Priority { previous, .. } if pending.source.universe == source.universe => {
                            Some(previous)
                        }
                        _ => None,
                    })
                    .unwrap_or(source.priority)
            } else {
                source.priority
            };
            let result = (|| {
                let operation = match &ready.operation {
                    Operation::Priority(priority) => {
                        let transport = self.transport.as_ref().ok_or("DMX transport retired")?;
                        self.pending_sends.push_back(transport.send_priority(
                            source.universe,
                            *priority,
                            ready.clone(),
                        )?);
                        return Ok(());
                    }
                    Operation::Frame(operation) => operation,
                };
                let slots = match operation {
                    DmxCommandRequest::SetChannel { channel, value } => {
                        let baseline = self.baseline(ready);
                        let mut frame = DmxFrame::with_metadata(source.universe, 0, priority, baseline.clone())?;
                        frame.set_channel(*channel, *value)?;
                        frame.slots
                    }
                    DmxCommandRequest::SendFrame { slots } => slots.clone(),
                    DmxCommandRequest::SetChannels { channel, slots } => {
                        let baseline = self.baseline(ready);
                        let mut channels = baseline.clone();
                        channels.resize(DMX_SLOT_COUNT, 0);
                        let start = usize::from(*channel - 1);
                        channels[start..start + slots.len()].copy_from_slice(slots);
                        channels
                    }
                    DmxCommandRequest::Blackout => DmxFrame::blackout(source.universe)?.slots,
                };
                let frame = DmxFrame::with_metadata(source.universe, 0, priority, slots)?;
                let transport = self.transport.as_ref().ok_or("DMX transport retired")?;
                let receipt = transport.send_prepared(frame.clone(), ready.clone())?;
                self.pending_sends.push_back(receipt);
                self.output_slots.insert(source.universe, frame.slots);
                self.outgoing.authored.insert(source.universe, source.output);
                Ok::<_, String>(())
            })();
            if let Err(error) = result {
                // A live native mailbox can be temporarily full. Keep the same
                // prepared identity and its source lease; do not decode or replay it.
                if self.transport.as_ref().is_some_and(DmxTransportHandle::is_ready) {
                    self.outgoing.pending.push_front(pending);
                    self.outgoing.retry_at = Some(Instant::now() + Duration::from_millis(250));
                    if let Some(wake) = &self.wake {
                        wake.later(Duration::from_millis(250));
                    }
                    return;
                }
                self.set_transport_warning(ctx, &error);
                continue;
            }
            if matches!(ready.operation, Operation::Frame(_)) && !matches!(source.input, Input::Property(_)) {
                self.outgoing.reflect.insert(source.universe, ready.clone());
            }
        }
        if self.outgoing.pending.is_empty() {
            for (universe, ready) in std::mem::take(&mut self.outgoing.reflect) {
                self.reflect_output(ctx, &snapshot, universe, ready);
            }
        } else {
            self.request_service();
        }
    }

    fn baseline<'a>(&'a self, ready: &'a Prepared) -> &'a Vec<u8> {
        let source = &ready.source;
        if self.outgoing.authored.get(&source.universe) == Some(&source.output)
            || matches!(source.input, Input::Channel { .. })
        {
            if let Some(slots) = self.output_slots.get(&source.universe) {
                return slots;
            }
        }
        ready.baseline.as_ref().expect("prepared channel change has a baseline")
    }

    pub(in super::super) fn invalidate_output_baseline(&mut self, universe: u16) {
        self.outgoing.authored.remove(&universe);
        self.outgoing.projection.remove(&universe);
        self.output_slots.remove(&universe);
    }

    fn reflect_output(
        &mut self,
        ctx: &mut ProcessCtx,
        snapshot: &ProcessTreeSnapshot,
        universe: u16,
        ready: RetainedPayload<Prepared>,
    ) {
        let source = &ready.source;
        if source.rejection(snapshot).is_some() {
            return;
        }
        let current = snapshot
            .subtree_revision(source.output.0)
            .map(|revision| (source.output.0, revision));
        if current != Some(source.output) {
            let own_projection = self.outgoing.projection.get(&universe).is_some_and(|projected| {
                universes::read_levels(snapshot, source.output.0).is_some_and(|levels| {
                    levels
                        .iter()
                        .enumerate()
                        .all(|(index, level)| *level == projected.get(index).copied().unwrap_or_default())
                })
            });
            if !own_projection {
                return;
            }
        }
        use golden_core::edit::{Edit, EditPreconditions, NodeReadGuard};
        let mut guards = Vec::with_capacity(2 + source.key.configuration.len());
        guards.push(NodeReadGuard::capture_structure(snapshot, self.id()).unwrap());
        guards.push(NodeReadGuard::capture_subtree(snapshot, source.output.0).unwrap());
        for (id, _) in &source.key.configuration {
            guards.push(NodeReadGuard::capture_subtree(snapshot, *id).unwrap());
        }
        ctx.edits.push(Edit::CheckPreconditions {
            preconditions: EditPreconditions::new(guards, vec![source.session.clone()]).unwrap(),
        });
        let slots = &self.output_slots[&universe];
        universes::project_levels(ctx, snapshot, self.id(), source.output.0, slots);
        self.outgoing.projection.insert(universe, slots.clone());
        ctx.edits.retain_payload(ready);
    }

    pub(in super::super) fn output_needs_snapshot(&self) -> bool {
        self.has_pending_output() && self.outgoing.retry_at.is_none_or(|at| Instant::now() >= at)
    }
    pub(in super::super) fn output_retry_at(&self) -> Option<Instant> {
        self.outgoing.retry_at
    }
    pub(in super::super) fn has_pending_output(&self) -> bool {
        !self.outgoing.pending.is_empty()
    }
    pub(in super::super) fn clear_output(&mut self) {
        if !self.outgoing.pending.is_empty() {
            golden_core::logerror!(format!(
                "DMX retired {} pending requests; they were not sent",
                self.outgoing.pending.len()
            ));
        }
        self.outgoing = Outgoing::default();
        self.output_slots.clear();
    }
}
