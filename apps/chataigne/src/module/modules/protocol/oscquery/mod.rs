mod commands;
mod discovery;
mod namespace;
mod projection;
#[cfg(test)]
mod tests;
mod transport;
pub use commands::OscQueryRefreshCommand;

use crate::app::module::{common::worker_wake::ModuleWake, ModuleDataCapabilities};
use golden_core::{
    edit::{Edit, EditCompletion, EditCompletionStatus},
    engine::NodeExecutionRule,
    events::{Event, EventKind},
    node::{Node, NodeCreationContext, NodeId, NodeScriptDescriptor},
    parameter::{Enum, ParamValue, ParameterEnumDomainPolicy, ParameterEnumOption, ParameterEventBehaviour},
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};
use golden_io::PendingDrainState;
use namespace::{message_weight, value_weight, Address, Outgoing};
use projection::{address_at, options, Bindings, Values};
use rosc::OscMessage;
use std::{collections::BTreeMap, num::NonZeroUsize, sync::Arc, time::Duration};
use transport::{Command, Configuration, Incoming, Transport};

const WARNING: &str = "oscquery_connection";
const OUTPUT_WARNING: &str = "oscquery_output";
const COMMANDS: &[&str] = &[commands::REFRESH];
const METHODS: &[&str] = &["refresh", "setListening", "setBranchSynced"];

fn source_options() -> Vec<ParameterEnumOption> {
    options(&[("discovered", "Discovered Server"), ("manual", "Manual")])
}

fn transport_options() -> Vec<ParameterEnumOption> {
    options(&[("auto", "Advertised"), ("udp", "UDP"), ("tcp", "TCP")])
}

fn direction_options() -> Vec<ParameterEnumOption> {
    options(&[("remote", "Pull Remote Values"), ("local", "Push Local Values")])
}

fn server_options() -> Vec<ParameterEnumOption> {
    options(&[("none", "Select a Server")])
}

#[golden_core::node("oscquery_module", label = "OSCQuery")]
#[children(
    folder(connection) {
        source: Enum = "discovered" (
            label = "Server Source",
            description = "Choose a server discovered on the local network or enter its address manually.",
            enum_options = source_options()
        );
        discovered_server: Enum = "none" (
            label = "Discovered Server",
            description = "OSCQuery servers advertised on the local network.",
            enum_options = server_options(),
            enum_domain = ParameterEnumDomainPolicy::Open
        );
        query_host: String = "127.0.0.1".to_string() (label = "HTTP Host", description = "Hostname or IP address for a manual connection.");
        query_port: i32 = 9010 [1..65535] (
            label = "HTTP Port",
            description = "HTTP port used to query the manually configured server.",
            widget = "text"
        );
        websocket_host: String = String::new() (label = "WebSocket Host", description = "Blank uses WS_IP or the HTTP host.");
        websocket_port: i32 = 0 [0..65535] (label = "WebSocket Port", description = "Zero uses WS_PORT or the HTTP port.", widget = "text");
        websocket_path: String = "/".to_string() (
            label = "WebSocket Path",
            description = "Path on the WebSocket server used to receive live updates."
        );
        osc_host: String = String::new() (label = "OSC Host", description = "Blank uses OSC_IP or the HTTP host.");
        osc_port: i32 = 0 [0..65535] (label = "OSC Port", description = "Zero uses OSC_PORT or the HTTP port.", widget = "text");
        osc_transport: Enum = "auto" (
            label = "OSC Transport",
            description = "Choose UDP, TCP, or the protocol advertised by the server. Advertised falls back to UDP.",
            enum_options = transport_options()
        );
        [base_children];
    }
    folder(parameters) {
        sync_direction: Enum = "remote" (
            label = "On Connection",
            description = "Pull remote values or push matching local writable values on every connection.",
            enum_options = direction_options()
        );
        listen_by_default: bool = false (label = "Listen by Default", description = "Listen to all remote methods unless an address overrides this setting.");
        folder(excluded_branches, label = "Excluded Branches") {}
        [base_children];
    }
)]
pub struct OscQueryModule {
    base: crate::app::ModuleBase,
    #[state(default = Runtime::default())]
    runtime: Runtime,
}

#[derive(Default)]
struct Runtime {
    wake: Option<ModuleWake>,
    transport: Option<Transport>,
    config: Option<Configuration>,
    config_dirty: bool,
    session: Option<u64>,
    ready: bool,
    listen_supported: bool,
    root: Option<Arc<Address>>,
    bindings: Bindings,
    catalog: Vec<String>,
    catalog_dirty: bool,
    pending_branches: BTreeMap<String, bool>,
    topology: Option<EditCompletion>,
    refresh_mode: Option<Values>,
    subscriptions_dirty: bool,
    startup_push: Option<Vec<Outgoing>>,
}

impl OscQueryModule {
    pub fn create() -> Self {
        Self::new(crate::app::ModuleBase::create_with_command_types(COMMANDS))
    }

    fn configuration(&self) -> Configuration {
        Configuration {
            discover: self.source.get_ref().as_str() == "discovered",
            service: self.discovered_server.get_ref().as_str().to_owned(),
            host: self.query_host.get_ref().clone(),
            query_port: self.query_port.get().clamp(1, 65535) as u16,
            ws_host: self.websocket_host.get_ref().clone(),
            ws_port: self.websocket_port.get().clamp(0, 65535) as u16,
            ws_path: self.websocket_path.get_ref().clone(),
            osc_host: self.osc_host.get_ref().clone(),
            osc_port: self.osc_port.get().clamp(0, 65535) as u16,
            osc_transport: self.osc_transport.get_ref().as_str().to_owned(),
        }
    }

    fn wake(&self) {
        if let Some(wake) = &self.runtime.wake {
            wake.notifier.notify();
        }
    }

    fn retry(&self) {
        if let Some(wake) = &self.runtime.wake {
            wake.later(Duration::from_millis(250));
        }
    }

    fn configure_transport(&mut self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot) {
        self.runtime.config_dirty = false;
        let enabled = snapshot.node(self.id()).is_some_and(|node| node.enabled);
        let config = enabled.then(|| self.configuration());
        if config == self.runtime.config && (config.is_none() || self.runtime.transport.is_some()) {
            return;
        }
        self.runtime.transport = None;
        self.runtime.config = config.clone();
        self.disconnect(ctx, None);
        let Some(config) = config else { return };
        let Some(wake) = &self.runtime.wake else { return };
        match Transport::start(config, wake.notifier.clone()) {
            Ok(transport) => self.runtime.transport = Some(transport),
            Err(error) => {
                self.disconnect(ctx, Some(error));
                self.retry();
            }
        }
    }

    fn disconnect(&mut self, ctx: &mut ProcessCtx, reason: Option<String>) {
        self.runtime.session = None;
        self.runtime.ready = false;
        self.runtime.listen_supported = false;
        self.runtime.startup_push = None;
        self.base.set_connected(ctx, false);
        self.base.set_data_capabilities(ctx, ModuleDataCapabilities::default());
        if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            ctx.set_node_warning_with(self.id(), Some(WARNING), reason, None);
        } else {
            ctx.clear_node_warning(self.id(), Some(WARNING));
        }
    }

    fn publish_catalog(&self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot) {
        let id = self.discovered_server.id();
        let Some(node) = snapshot.node(id) else { return };
        let Some(ParamValue::Enum(selected)) = &node.param_value else {
            return;
        };
        let mut choices = server_options();
        for name in &self.runtime.catalog {
            let label = name.split("._oscjson._tcp.").next().unwrap_or(name);
            choices.extend(options(&[(name, label)]));
        }
        if !choices.iter().any(|option| &option.variant_id == selected) {
            choices.extend(options(&[(selected, &format!("{selected} (Unavailable)"))]));
        }
        let choices = choices.into();
        if node
            .param_constraints
            .as_ref()
            .is_none_or(|constraints| constraints.enum_options != choices)
        {
            ctx.edits.push(Edit::SetParamEnumOptions {
                node: id,
                expected_uuid: node.uuid,
                expected_value: ParamValue::Enum(selected.clone()),
                selected_value: None,
                options: choices,
            });
        }
    }

    fn receive(&mut self, ctx: &mut ProcessCtx) {
        let Some(transport) = &self.runtime.transport else {
            return;
        };
        let mut events = Vec::new();
        let drain = transport
            .worker
            .drain_events(&mut events, NonZeroUsize::new(32).unwrap());
        let pending = transport.worker.has_pending();
        for event in events {
            match event {
                Incoming::Catalog(catalog) => {
                    self.runtime.catalog = catalog;
                    self.runtime.catalog_dirty = true;
                }
                Incoming::Namespace { session, root } => {
                    let first = self.runtime.session != Some(session);
                    self.runtime.session = Some(session);
                    self.runtime.root = Some(root);
                    if first {
                        self.runtime.startup_push = Some(Vec::new());
                        self.runtime.refresh_mode = Some(if self.sync_direction.get_ref().as_str() == "local" {
                            Values::Local
                        } else {
                            Values::Remote
                        });
                    } else if !matches!(self.runtime.refresh_mode, Some(Values::Local | Values::Remote)) {
                        self.runtime.refresh_mode = Some(if self.runtime.listen_supported {
                            Values::Keep
                        } else {
                            Values::Poll
                        });
                    }
                }
                Incoming::Connected { session, listen } if self.runtime.session == Some(session) => {
                    self.runtime.ready = true;
                    self.runtime.listen_supported = listen;
                    self.base.set_connected(ctx, true);
                    self.base
                        .set_data_capabilities(ctx, ModuleDataCapabilities::new(true, true));
                    ctx.clear_node_warning(self.id(), Some(WARNING));
                }
                Incoming::Packet { session, message, .. } if self.runtime.session == Some(session) => {
                    self.receive_packet(ctx, message);
                }
                Incoming::Disconnected(reason) | Incoming::Error(reason) => self.disconnect(ctx, Some(reason)),
                _ => {}
            }
        }
        if drain.state == PendingDrainState::Disconnected {
            self.runtime.transport = None;
            self.retry();
        } else if pending {
            self.wake();
        }
    }

    fn receive_packet(&self, ctx: &mut ProcessCtx, message: OscMessage) {
        let Some((target, method)) = self.target(&message.addr) else {
            return;
        };
        if !self.runtime.bindings.subscribed.contains(&message.addr) {
            return;
        }
        let Some(values) = method.decode(&message.args) else {
            return;
        };
        if method.args.is_empty() {
            if let Some(node) = target.args.first() {
                ctx.set_param_from(self.id(), *node, ParamValue::Trigger(), ParameterEventBehaviour::Append);
            }
        } else {
            for (id, value) in target.args.iter().zip(values) {
                let behaviour = if matches!(value, ParamValue::Trigger()) {
                    ParameterEventBehaviour::Append
                } else {
                    ParameterEventBehaviour::Coalesce
                };
                ctx.set_param_from(self.id(), *id, value, behaviour);
            }
        }
        self.base.emit_incoming_traffic(ctx);
        if self.base.log_incoming_enabled() {
            golden_core::log!(origin = self.id(); format!("OSCQuery received {}", message.addr));
        }
    }

    fn values_and_exclusions(&self, snapshot: &ProcessTreeSnapshot) -> Option<(NodeId, NodeId)> {
        Some((
            self.base.values_id()?,
            snapshot.find_child_by_decl_id(self.base.parameters_id()?, "excluded_branches")?,
        ))
    }

    fn target(&self, path: &str) -> Option<(&projection::Target, &namespace::Method)> {
        Some((
            self.runtime.bindings.paths.get(path)?,
            address_at(self.runtime.root.as_ref()?, path)?.method.as_ref()?,
        ))
    }

    fn update_projection(&mut self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot) {
        let Some((values, exclusions)) = self.values_and_exclusions(snapshot) else {
            return;
        };
        if let Some(receipt) = &self.runtime.topology {
            match receipt.status() {
                EditCompletionStatus::Pending => {
                    self.wake();
                    return;
                }
                EditCompletionStatus::Failed => {
                    self.runtime.refresh_mode.get_or_insert(Values::Keep);
                }
                EditCompletionStatus::Applied => {}
            }
            self.runtime.topology = None;
        }
        if !self.runtime.pending_branches.is_empty() {
            let mut restoring = false;
            for (path, sync) in std::mem::take(&mut self.runtime.pending_branches) {
                let entry = projection::exclusion(snapshot, exclusions, &path);
                match (sync, entry) {
                    (true, Some(node)) => {
                        ctx.edits.push(Edit::RemoveNode { node });
                        restoring = true;
                    }
                    (false, None) => projection::add_exclusion(ctx, exclusions, &path),
                    _ => {}
                }
            }
            if restoring && self.runtime.ready && self.runtime.startup_push.is_none() && self.refresh().is_ok() {
                self.runtime.refresh_mode = None;
            } else {
                self.runtime.refresh_mode.get_or_insert(Values::Keep);
                self.wake();
            }
            return;
        }
        let Some(root) = &self.runtime.root else { return };
        let listen = self.listen_by_default.get();
        if let Some(mode) = self.runtime.refresh_mode.take() {
            let (mut edits, push) = projection::reconcile(self.id(), snapshot, values, exclusions, root, mode, listen);
            if mode == Values::Local && self.runtime.startup_push.is_some() {
                self.runtime.startup_push = Some(push);
            }
            self.runtime.subscriptions_dirty = true;
            let receipt = edits.completion();
            let edits = edits.drain();
            if !edits.is_empty() {
                self.runtime.topology = Some(receipt);
                ctx.edits.pending.extend(edits);
                self.wake();
                return;
            }
        }
        if !self.runtime.subscriptions_dirty && self.runtime.startup_push.is_none() {
            return;
        }
        let bindings = projection::bind(snapshot, values, root, listen);
        let changed = self.runtime.bindings.subscribed != bindings.subscribed;
        self.runtime.bindings = bindings;
        self.runtime.subscriptions_dirty = false;
        if !(changed || self.runtime.startup_push.is_some()) {
            return;
        }
        let (Some(transport), Some(session)) = (&self.runtime.transport, self.runtime.session) else {
            return;
        };
        let subscriptions = self.runtime.bindings.subscribed.clone();
        let push = self.runtime.startup_push.take().unwrap_or_default();
        let weight = 256
            + subscriptions.iter().map(|path| 64 + path.capacity()).sum::<usize>()
            + push
                .iter()
                .map(|message| message_weight(&message.message))
                .sum::<usize>();
        if let Err(error) = transport.send(
            Command::Synchronize {
                session,
                subscriptions,
                push,
            },
            weight,
        ) {
            // Restart with a fresh handshake so local-value sync and subscriptions are rebuilt together.
            self.runtime.transport = None;
            self.disconnect(ctx, Some(error));
            self.retry();
        }
    }

    fn refresh(&self) -> Result<(), String> {
        self.runtime
            .transport
            .as_ref()
            .ok_or("OSCQuery module is disabled or unavailable")?
            .send(Command::Refresh, 1)
    }

    fn needs_projection_snapshot(&self) -> bool {
        self.runtime.catalog_dirty
            || self.runtime.topology.is_some()
            || self.runtime.refresh_mode.is_some()
            || self.runtime.subscriptions_dirty
            || self.runtime.startup_push.is_some()
            || !self.runtime.pending_branches.is_empty()
    }

    fn connection_setting(&self, param: NodeId) -> bool {
        [
            self.source.id(),
            self.discovered_server.id(),
            self.query_host.id(),
            self.query_port.id(),
            self.websocket_host.id(),
            self.websocket_port.id(),
            self.websocket_path.id(),
            self.osc_host.id(),
            self.osc_port.id(),
            self.osc_transport.id(),
        ]
        .contains(&param)
    }

    fn set_branch_synced(&mut self, ctx: &ProcessCtx, path: &str, sync: bool) -> Result<(), String> {
        if path == "/" || !namespace::valid_path(path) {
            return Err("Supply a valid non-root OSCQuery branch address".into());
        }
        let is_excluded = ctx
            .tree_snapshot()
            .and_then(|snapshot| {
                let (_, exclusions) = self.values_and_exclusions(snapshot)?;
                projection::exclusion(snapshot, exclusions, path)
            })
            .is_some();
        if !is_excluded
            && !self
                .runtime
                .bindings
                .exclusions
                .values()
                .any(|candidate| candidate == path)
        {
            return Err(format!("Unknown OSCQuery branch '{path}'"));
        }
        self.runtime.pending_branches.insert(path.into(), sync);
        self.wake();
        Ok(())
    }

    fn send_changed(&self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot, param: NodeId, value: &ParamValue) {
        let Some(path) = self.runtime.bindings.arguments.get(&param) else {
            return;
        };
        let Some((target, method)) = self.target(path) else {
            return;
        };
        let (Some(transport), Some(session)) = (&self.runtime.transport, self.runtime.session) else {
            return;
        };
        if !method.writable || !self.runtime.ready {
            return;
        }
        let result = projection::message(snapshot, path, method, &target.args, Some((param, value)))
            .ok_or_else(|| format!("Invalid OSCQuery value for '{path}'"))
            .and_then(|message| {
                let weight = message_weight(&message.message);
                transport.send(Command::Send { session, message }, weight)
            });
        match result {
            Ok(()) => {
                ctx.clear_node_warning(self.id(), Some(OUTPUT_WARNING));
                self.base.emit_outgoing_traffic(ctx);
                if self.base.log_outgoing_enabled() {
                    golden_core::log!(origin = self.id(); format!("OSCQuery queued {path}"));
                }
            }
            Err(error) => ctx.set_node_warning_with(self.id(), Some(OUTPUT_WARNING), error, None),
        }
    }
}

#[golden_core::item("module", node = "oscquery_module", via = base, from_struct, menu_path = ["Network"])]
impl Node for OscQueryModule {
    fn init(&mut self, ctx: &mut ProcessCtx) {
        self.base.init(ctx);
    }

    fn on_node_ready(&mut self, ctx: &mut ProcessCtx, _creation: NodeCreationContext) {
        match ctx
            .node_waker()
            .map_err(|error| error.to_string())
            .and_then(ModuleWake::new)
        {
            Ok(wake) => {
                self.runtime.wake = Some(wake);
                self.wake();
            }
            Err(error) => self.disconnect(ctx, Some(error)),
        }
    }

    fn on_worker_wake(&mut self, ctx: &mut ProcessCtx) {
        let snapshot = ctx.tree_snapshot_arc();
        if self.runtime.config_dirty || self.runtime.transport.is_none() {
            if let Some(snapshot) = &snapshot {
                self.configure_transport(ctx, snapshot);
            }
        }
        self.receive(ctx);
        if let Some(snapshot) = &snapshot {
            if self.runtime.catalog_dirty {
                self.runtime.catalog_dirty = false;
                self.publish_catalog(ctx, snapshot);
            }
            self.update_projection(ctx, snapshot);
        } else if self.needs_projection_snapshot() {
            self.wake();
        }
    }

    fn destroy(&mut self, _ctx: &mut ProcessCtx) {
        self.runtime.transport = None;
        self.runtime.wake = None;
    }

    fn needs_update(&self) -> bool {
        false
    }

    fn execution_rule(&self) -> NodeExecutionRule {
        NodeExecutionRule::passive()
    }

    fn worker_wake_requires_tree_snapshot(&self) -> bool {
        self.runtime.config_dirty || self.runtime.transport.is_none() || self.needs_projection_snapshot()
    }

    fn worker_wake_when_disabled(&self) -> bool {
        self.runtime.transport.is_some()
    }

    fn on_effective_enabled_changed(&mut self, ctx: &mut ProcessCtx, enabled: bool) {
        if enabled {
            self.wake();
        } else {
            self.runtime.transport = None;
            self.runtime.config = None;
            self.disconnect(ctx, None);
        }
    }

    fn child_event_interest_depth(&self, event: &Event) -> u32 {
        if matches!(event.kind, EventKind::ParamChanged { .. }) {
            u32::MAX
        } else {
            0
        }
    }

    fn on_param_change(&mut self, ctx: &mut ProcessCtx, param: NodeId, old: ParamValue) {
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            return;
        };
        self.base.emit_script_param_callback(ctx, &snapshot, param, &old);
        if self.listen_by_default.id() == param || self.runtime.bindings.listeners.contains(&param) {
            self.runtime.subscriptions_dirty = true;
            self.wake();
        }
        if let Some(path) = self.runtime.bindings.exclusions.get(&param).cloned() {
            let _ = self.set_branch_synced(ctx, &path, false);
        }
        if let Some(path) = projection::restore_path(
            &snapshot,
            self.values_and_exclusions(&snapshot).map(|(_, list)| list),
            param,
        ) {
            let _ = self.set_branch_synced(ctx, path, true);
        }
        let Some(EventKind::ParamChanged { new_value, source, .. }) = ctx.current_event().map(|event| &event.kind)
        else {
            return;
        };
        if *source != Some(self.id())
            && self.runtime.bindings.arguments.contains_key(&param)
            && value_weight(new_value) <= namespace::MAX_VALUE
        {
            let value = new_value.clone();
            self.send_changed(ctx, &snapshot, param, &value);
        }
        if self.connection_setting(param) {
            self.runtime.config_dirty = true;
            self.runtime.catalog_dirty |= self.discovered_server.id() == param;
            self.wake();
        }
    }

    fn engine_script_descriptor(&self) -> NodeScriptDescriptor {
        let mut descriptor = NodeScriptDescriptor::for_node(self.node_data(), self.get_type());
        descriptor.add_methods(METHODS.iter().copied());
        descriptor
    }

    fn engine_call_script_method(
        &mut self,
        ctx: &mut ProcessCtx,
        method: &str,
        args: &[ParamValue],
    ) -> Result<bool, String> {
        match (method, args) {
            ("refresh", []) => self.refresh()?,
            ("setListening", [ParamValue::Str(path), ParamValue::Bool(listen)]) => {
                let node = self
                    .runtime
                    .bindings
                    .paths
                    .get(path)
                    .and_then(|target| target.listen)
                    .ok_or_else(|| format!("Unknown OSCQuery address '{path}'"))?;
                ctx.set_param(node, ParamValue::Enum(if *listen { "on" } else { "off" }.into()));
            }
            ("setBranchSynced", [ParamValue::Str(path), ParamValue::Bool(sync)]) => {
                self.set_branch_synced(ctx, path, *sync)?
            }
            (method, _) if METHODS.contains(&method) => return Err(format!("Invalid arguments for OSCQuery {method}")),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn project_create(node_type: &str) -> Option<Self> {
        (node_type == Self::NODE_TYPE).then(Self::create)
    }
}
