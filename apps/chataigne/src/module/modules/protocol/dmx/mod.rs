mod frame;
mod outgoing;
mod persistence;
mod service;
mod settings;
mod transport;
mod universes;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use golden_core::{
    engine::NodeExecutionRule,
    events::Event,
    node,
    node::{
        Node, NodeCreationContext, NodeId, NodeScriptDescriptor, UserContainerRules, UserCreatableItem,
        UserItemCreationContext,
    },
    parameter::{Enum, ParamValue},
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};
use golden_io::ReconnectBackoff;

pub(crate) use crate::app::module_modules_protocol_dmx_commands::DMX_COMMAND_TYPES;
pub(crate) use frame::{DMX_SLOT_COUNT, DmxFrame, parse_slots_json};
pub(crate) use outgoing::{DmxCommandRequest, dispatch as queue_dmx_command};
pub(crate) use persistence::migrate_command_children;
use settings::UsbDiscovery;
pub(crate) use transport::{DmxProtocol, DmxTransportConfig, DmxTransportHandle, DmxWorkerEvent};
use transport::{ReceivedFrame, SendReceipt, SendStatus};
use universes::DEFAULT_UNIVERSE;

const DMX_COMPILED_KERNEL: &str = "chataigne.runtime.dmx";
const DMX_TRANSPORT_WARNING_ID: &str = "dmx_transport";
const DMX_SCRIPT_METHODS: &[&str] = &["setChannel", "setChannels", "sendFrame", "blackout"];

#[node("dmx_universe_list", label = "Universes")]
pub struct DmxUniverseList {}

#[node("dmx_universe_list", from_struct)]
impl Node for DmxUniverseList {
    fn project_create(node_type: &str) -> Option<Self> {
        (node_type == Self::NODE_TYPE).then(Self::new)
    }

    fn user_container_rules(&self) -> Option<UserContainerRules> {
        Some(UserContainerRules::new(&[universes::UNIVERSE_ITEM_KIND]))
    }

    fn user_container_accepts_item(&self, node_type: &str, item_kind: &str) -> bool {
        node_type == "int" && item_kind == universes::UNIVERSE_ITEM_KIND
    }

    fn user_creatable_items(&self) -> Vec<UserCreatableItem> {
        vec![UserCreatableItem::new("int", universes::UNIVERSE_ITEM_KIND, "Universe")]
    }

    fn create_user_item(&self, node_type: &str) -> Option<Box<dyn Node>> {
        (node_type == "int").then(|| Box::new(universes::universe_number(DEFAULT_UNIVERSE)) as Box<dyn Node>)
    }

    fn create_user_item_tree_with_context(
        &self,
        node_type: &str,
        context: &UserItemCreationContext<'_>,
    ) -> Option<golden_core::edit::NodeTree> {
        if node_type != "int" {
            return None;
        }
        universes::allocate_universe(self, context)
    }

    fn on_node_ready(&mut self, ctx: &mut ProcessCtx, context: NodeCreationContext) {
        if context == NodeCreationContext::Fresh && self.node_data().first_child.is_none() {
            ctx.edits.push(golden_core::edit::Edit::AddUserItem {
                node: Box::new(universes::universe_number(DEFAULT_UNIVERSE)),
                parent: self.id(),
                prev_sibling: None,
            });
        }
    }
}

#[node("dmx_module", label = "DMX")]
#[children(
    folder(connection) {
        transport_type: Enum = "artnet" (
            label = "Transport",
            description = "How DMX is sent and received. Choose a USB interface, Art-Net, or sACN.",
            enum_options = settings::transport_options()
        );
        usb_profile: Enum = "pro" (
            label = "USB Device Type",
            description = "Protocol used by the connected USB DMX interface.",
            enum_options = settings::usb_profile_options(),
            show_in_inspector_content = false
        );
        usb_port: Enum = "none" (
            label = "USB Serial Port",
            description = "Serial port used by the USB DMX interface.",
            enum_options = ["none (default)"],
            show_in_inspector_content = false
        );
        usb_device_serial: String = String::new() (
            label = "Device Serial Number",
            description = "Leave empty to use a single detected uDMX interface. Enter a USB serial number to distinguish multiple interfaces.",
            show_in_inspector_content = false
        );
        usb_receive: bool = false (
            label = "Receive",
            description = "Use the adapter's DMX input instead of its output.",
            show_in_inspector_content = false
        );
        network_interface: Enum = "any" (
            label = "Network Interface",
            description = "Network interface used for DMX input and output.",
            enum_options = ["any (default)"]
        );
        receive_enabled: bool = false (
            label = "Receive",
            description = "Receive the listed DMX universes on the protocol's UDP port."
        );
        listen_port: i32 = i32::from(DmxProtocol::ArtNet.default_port()) [1..65535] (
            label = "Port",
            description = "UDP port used for protocol input and unicast or broadcast output.",
            widget = "text"
        );
        destination: String = "255.255.255.255".to_string() (
            label = "Destination",
            description = "Art-Net destination IP, optionally followed by a port."
        );
        sacn_listen_port: i32 = i32::from(DmxProtocol::Sacn.default_port()) [1..65535] (
            label = "Port",
            description = "UDP input port and default port for unicast output.",
            widget = "text",
            show_in_inspector_content = false
        );
        sacn_destination: String = String::new() (
            label = "Destination",
            description = "Destination IP and optional port. Leave empty for universe multicast.",
            show_in_inspector_content = false
        );
    }
    folder(parameters) {
        node universes: DmxUniverseList = DmxUniverseList::new() (
            description = "Network universe numbers. Art-Net universe 1 corresponds to port address 0."
        );
        priority: i32 = 100 [0..200] (
            label = "Priority",
            description = "sACN source priority.",
            show_in_inspector_content = false
        );
    }
    folder(values) {
        dropped_frames: i32 = 0 (
            label = "Dropped Frames",
            description = "Frames replaced by newer input before the engine consumed them.",
            read_only = true
        );
    }
)]
pub struct DmxModule {
    base: crate::app::ModuleBase,
    usb_discovery: UsbDiscovery,
    settings_dirty: bool,
    transport: Option<DmxTransportHandle>,
    last_transport_config: Option<DmxTransportConfig>,
    transport_dirty: bool,
    output_slots: BTreeMap<u16, Vec<u8>>,
    dirty_channels: BTreeSet<u16>,
    universes_dirty: bool,
    active_universes: Result<Vec<u16>, String>,
    reconnect: ReconnectBackoff,
    retry_at: Option<Instant>,
    pending_sends: VecDeque<SendReceipt>,
    wake: Option<crate::app::module::common::worker_wake::ModuleWake>,
    outgoing: outgoing::Outgoing,
    continuity: transport::UniverseContinuity,
}

impl DmxModule {
    pub fn create() -> Self {
        Self::new(
            crate::app::ModuleBase::create_with_command_types(DMX_COMMAND_TYPES),
            UsbDiscovery::default(),
            true,
            None,
            None,
            true,
            BTreeMap::new(),
            BTreeSet::new(),
            true,
            Ok(Vec::new()),
            ReconnectBackoff::new(Duration::from_millis(250), Duration::from_secs(8)),
            None,
            VecDeque::new(),
            None,
            outgoing::Outgoing::default(),
            transport::UniverseContinuity::default(),
        )
    }

    fn transport_config(&self) -> Result<Option<DmxTransportConfig>, String> {
        let protocol = self.protocol();
        let source_id = *self.node_data().meta.uuid.0.as_bytes();
        if protocol == DmxProtocol::Usb {
            return self.usb_config().map(|config| {
                config.map(|usb| DmxTransportConfig {
                    protocol,
                    source_id,
                    bind_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                    listen_port: 0,
                    receive_enabled: self.usb_receiving(),
                    universe: DEFAULT_UNIVERSE,
                    extra_universes: Vec::new(),
                    destination: None,
                    usb: Some(usb),
                })
            });
        }
        let (listen_port, destination) = if protocol == DmxProtocol::ArtNet {
            (self.listen_port.get(), self.destination.get_ref())
        } else {
            (self.sacn_listen_port.get(), self.sacn_destination.get_ref())
        };
        if self.network_interface.get_ref().as_str().len() > 128 || destination.len() > 128 {
            return Err("DMX interface and destination text are limited to 128 bytes".into());
        }
        let bind_host = crate::app::module::common::network_interfaces::bind_host_for_interface_variant(
            self.network_interface.get_ref().as_str(),
        );
        let bind_ip = bind_host
            .parse::<IpAddr>()
            .map_err(|_| "DMX network interface must be an IP address or any".to_owned())?;
        let listen_port =
            u16::try_from(listen_port).map_err(|_| "DMX UDP port must be between 1 and 65535".to_string())?;
        let universes = self.active_universes.as_ref().map_err(Clone::clone)?;
        let Some((&universe, extras)) = universes.split_first() else {
            return Ok(None);
        };
        let destination = parse_destination(destination.as_str(), listen_port, protocol)?;
        Ok(Some(DmxTransportConfig {
            protocol,
            source_id,
            bind_ip,
            listen_port,
            receive_enabled: self.receive_enabled.get(),
            universe,
            extra_universes: extras.to_vec(),
            destination,
            usb: None,
        }))
    }

    fn module_enabled(&self, snapshot: &ProcessTreeSnapshot) -> bool {
        snapshot.node(self.id()).is_some_and(|node| node.enabled)
    }

    fn refresh_transport(&mut self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot) {
        self.transport_dirty = false;
        if !self.module_enabled(snapshot) {
            self.stop_transport();
            self.last_transport_config = None;
            self.retry_at = None;
            self.base.set_connected(ctx, false);
            self.clear_transport_warning(ctx);
            return;
        }

        let config = match self.transport_config() {
            Ok(Some(config)) => config,
            Ok(None) => {
                self.clear_output();
                self.stop_transport();
                self.continuity.retire_missing(|_| false);
                self.last_transport_config = None;
                self.retry_at = None;
                self.base.set_connected(ctx, false);
                self.clear_transport_warning(ctx);
                return;
            }
            Err(error) => {
                self.transport_failed(ctx, error);
                return;
            }
        };
        if self.transport.is_some() && self.last_transport_config.as_ref() == Some(&config) {
            return;
        }

        if self.transport.is_some() {
            self.stop_transport();
            self.clear_output();
        }
        let Some(wake) = &self.wake else { return };
        let priority = if config.protocol == DmxProtocol::Sacn {
            self.priority.get()
        } else {
            100
        };
        let Some(priority) = u8::try_from(priority).ok().filter(|priority| *priority <= 200) else {
            self.transport_failed(ctx, "DMX priority must be between 0 and 200".into());
            return;
        };
        self.continuity.set_priority(priority);
        match DmxTransportHandle::spawn_universes(config.clone(), wake.notifier.clone(), &mut self.continuity) {
            Ok(transport) => {
                self.transport = Some(transport);
                self.last_transport_config = Some(config);
                self.retry_at = None;
                self.base.set_connected(ctx, false);
                self.clear_transport_warning(ctx);
            }
            Err(error) => self.transport_failed(ctx, error),
        }
    }

    fn transport_failed(&mut self, ctx: &mut ProcessCtx, error: String) {
        self.stop_transport();
        self.clear_output();
        self.last_transport_config = None;
        self.base.set_connected(ctx, false);
        self.set_transport_warning(ctx, error.as_str());
        self.retry_at = Some(self.reconnect.schedule(Instant::now()));
        if let (Some(wake), Some(at)) = (&self.wake, self.retry_at) {
            wake.later(at.saturating_duration_since(Instant::now()));
        }
    }

    fn retry_due(&self) -> bool {
        self.retry_at.is_some_and(|retry_at| Instant::now() >= retry_at)
    }

    fn stop_transport(&mut self) {
        if let Some(mut transport) = self.transport.take() {
            transport.stop();
        }
    }

    fn set_transport_warning(&self, ctx: &mut ProcessCtx, message: &str) {
        if let Some(connection) = self.base.connection_id() {
            golden_core::node::NodeHandle::new(connection).set_warning_with(
                ctx,
                Some(DMX_TRANSPORT_WARNING_ID),
                message,
                None,
            );
        }
    }

    fn clear_transport_warning(&self, ctx: &mut ProcessCtx) {
        if let Some(connection) = self.base.connection_id() {
            golden_core::node::NodeHandle::new(connection).clear_warning(ctx, Some(DMX_TRANSPORT_WARNING_ID));
        }
    }

    fn drain_transport(&mut self, ctx: &mut ProcessCtx) {
        for _ in 0..self.pending_sends.len().min(16) {
            let receipt = self.pending_sends.pop_front().unwrap();
            match receipt.status() {
                SendStatus::Pending => self.pending_sends.push_back(receipt),
                SendStatus::Sent => self.base.emit_outgoing_traffic(ctx),
                SendStatus::Applied => {}
                SendStatus::FailedUnconfirmed | SendStatus::NotSent => {
                    let message = receipt
                        .failure()
                        .unwrap_or("DMX send cancelled or worker stopped; delivery is unconfirmed");
                    self.set_transport_warning(ctx, message);
                    golden_core::logerror!(message);
                }
            }
        }
        let Some(transport) = &self.transport else { return };
        let mut events = Vec::with_capacity(4);
        for _ in 0..4 {
            if let Some(event) = transport.take_status() {
                events.push(event);
            } else {
                break;
            }
        }
        let stopped = !transport.is_running();
        let frame = if !self.transport_dirty && ctx.tree_snapshot().is_some() {
            transport.take_frame()
        } else {
            None
        };
        let replaced_frames = if frame.is_some() {
            transport.take_replaced_frames()
        } else {
            0
        };
        for event in events {
            match event {
                DmxWorkerEvent::Ready => {
                    self.base.set_connected(ctx, true);
                    self.clear_transport_warning(ctx);
                    golden_core::node::NodeHandle::new(self.id()).clear_warning(ctx, Some("dmx_input"));
                    self.reconnect.reset();
                    if self.output_retry_at().is_none() {
                        if let Some(wake) = &self.wake {
                            wake.cancel_deadline();
                        }
                    }
                }
                DmxWorkerEvent::Warning(message) => self.set_transport_warning(ctx, &message),
                DmxWorkerEvent::InputLost => {
                    golden_core::node::NodeHandle::new(self.id()).set_warning_with(
                        ctx,
                        Some("dmx_input"),
                        "DMX input sources lost; holding last look",
                        None,
                    );
                }
                DmxWorkerEvent::InputRecovered => {
                    golden_core::node::NodeHandle::new(self.id()).clear_warning(ctx, Some("dmx_input"));
                }
                DmxWorkerEvent::Error(error) => {
                    self.transport_failed(ctx, error);
                    return;
                }
                #[cfg(test)]
                DmxWorkerEvent::Frame(_) => unreachable!(),
            }
        }
        if stopped {
            self.transport_failed(ctx, "DMX native worker stopped unexpectedly".into());
            return;
        }
        let Some(frame) = frame else { return };
        self.apply_received_frame(ctx, frame, replaced_frames);
    }

    fn apply_received_frame(
        &mut self,
        ctx: &mut ProcessCtx,
        frame: golden_io::RetainedPayload<ReceivedFrame>,
        replaced_frames: u64,
    ) {
        use golden_core::edit::{Edit, EditPreconditions, NodeReadGuard};
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            return;
        };
        let Some(configuration) = settings::configuration_nodes(&snapshot, self.id()) else {
            return;
        };
        let Some(group) = universes::group_id(&snapshot, self.id(), frame.universe) else {
            return;
        };
        let mut guards = Vec::with_capacity(3 + configuration.len());
        for id in [self.id(), group, self.dropped_frames.id()] {
            let Some(guard) = NodeReadGuard::capture_structure(&snapshot, id) else {
                return;
            };
            guards.push(guard);
        }
        for id in configuration {
            let Some(guard) = NodeReadGuard::capture_subtree(&snapshot, id) else {
                return;
            };
            guards.push(guard);
        }
        ctx.edits.push(Edit::CheckPreconditions {
            preconditions: EditPreconditions::new(guards, vec![frame.source.clone()])
                .expect("bounded DMX source reads"),
        });
        if replaced_frames > 0 {
            self.dropped_frames.set(
                ctx,
                self.dropped_frames
                    .get()
                    .saturating_add(i32::try_from(replaced_frames).unwrap_or(i32::MAX)),
            );
        }
        universes::project_levels(ctx, &snapshot, self.id(), group, &frame.slots);
        self.invalidate_output_baseline(frame.universe);
        self.base.emit_incoming_traffic(ctx);
        ctx.emit_custom_event(frame.callback.event(self.id()));
        ctx.edits.retain_payload(frame);
    }

    fn on_param_change_inner(&mut self, ctx: &mut ProcessCtx, param: NodeId) {
        if let Some(snapshot) = ctx.tree_snapshot_arc() {
            if snapshot
                .node(param)
                .and_then(|node| node.parent)
                .is_some_and(|parent| universes::list_id(&snapshot, self.id()) == Some(parent))
            {
                self.mark_universes_dirty();
            } else if let Some((universe, channel)) = universes::channel_address(&snapshot, self.id(), param) {
                if let Err(error) = self.capture_channel_change(ctx, universe, channel) {
                    self.set_transport_warning(ctx, &error);
                }
                return;
            }
        }
        if self.active_configuration_contains(param) {
            if self.transport_config().ok().flatten().as_ref() != self.last_transport_config.as_ref() {
                self.stop_transport();
                self.clear_output();
            }
            self.transport_dirty = true;
            self.retry_at = None;
            self.request_service();
        }
        if [
            self.transport_type.id(),
            self.usb_profile.id(),
            self.usb_receive.id(),
            self.receive_enabled.id(),
        ]
        .contains(&param)
        {
            self.settings_dirty = true;
            self.sync_settings(ctx);
        }
        if param == self.transport_type.id() {
            self.mark_universes_dirty();
        }
        if param == self.priority.id() && self.protocol() == DmxProtocol::Sacn {
            if let Err(error) = self.capture_priority_output(ctx) {
                self.set_transport_warning(ctx, &error);
            }
        }
    }
}

#[golden_core::item("module", node = "dmx_module", via = base, from_struct, menu_path = ["Lighting"])]
impl Node for DmxModule {
    fn project_create(node_type: &str) -> Option<Self> {
        (node_type == Self::NODE_TYPE).then(Self::create)
    }

    fn init(&mut self, ctx: &mut ProcessCtx) {
        self.base.init(ctx);
        if let Err(error) = self.register_service(ctx) {
            self.set_transport_warning(ctx, &error);
        }
        self.base.configure_command_tester(ctx, DMX_COMMAND_TYPES);
        crate::app::module::enable_module_authoring(self.node_data_mut());
        self.transport_dirty = true;
    }

    fn on_node_ready(&mut self, ctx: &mut ProcessCtx, _context: NodeCreationContext) {
        if let Err(error) = self.register_service(ctx) {
            self.set_transport_warning(ctx, &error);
            return;
        }
        self.settings_dirty = true;
        self.mark_universes_dirty();
        self.sync_settings(ctx);
        self.transport_dirty = true;
        self.request_service();
    }

    fn on_child_added(&mut self, ctx: &mut ProcessCtx, parent: NodeId, child: NodeId) {
        self.on_universe_structure_changed(ctx, parent, child);
    }

    fn on_child_removed(&mut self, ctx: &mut ProcessCtx, parent: NodeId, child: NodeId) {
        self.on_universe_structure_changed(ctx, parent, child);
    }

    fn on_child_reordered(&mut self, ctx: &mut ProcessCtx, parent: NodeId, child: NodeId) {
        self.on_universe_structure_changed(ctx, parent, child);
    }

    fn on_child_replaced(&mut self, ctx: &mut ProcessCtx, parent: NodeId, _old: NodeId, new: NodeId) {
        self.on_universe_structure_changed(ctx, parent, new);
    }

    fn on_child_moved(&mut self, ctx: &mut ProcessCtx, _child: NodeId, old_parent: NodeId, new_parent: NodeId) {
        if let Some(snapshot) = ctx.tree_snapshot() {
            if universes::list_id(snapshot, self.id()).is_some_and(|id| id == old_parent || id == new_parent) {
                self.mark_universes_dirty();
            }
        }
    }

    fn update(&mut self, ctx: &mut ProcessCtx) {
        self.service_io(ctx);
    }

    fn destroy(&mut self, _ctx: &mut ProcessCtx) {
        self.clear_output();
        self.wake = None;
        self.stop_transport();
    }

    fn needs_update(&self) -> bool {
        false
    }

    fn update_requires_tree_snapshot(&self) -> bool {
        self.service_needs_snapshot()
    }

    fn execution_rule(&self) -> NodeExecutionRule {
        NodeExecutionRule::passive().with_compiled_kernel(DMX_COMPILED_KERNEL)
    }
    fn on_worker_wake(&mut self, ctx: &mut ProcessCtx) {
        self.service_io(ctx);
    }
    fn worker_wake_requires_tree_snapshot(&self) -> bool {
        self.service_needs_snapshot()
    }
    fn worker_wake_when_disabled(&self) -> bool {
        self.settings_dirty
            || self.universes_dirty
            || self.protocol() == DmxProtocol::Usb
            || self.transport.is_some()
            || !self.pending_sends.is_empty()
    }

    fn child_event_interest_depth(&self, _event: &Event) -> u32 {
        u32::MAX
    }

    fn engine_script_descriptor(&self) -> NodeScriptDescriptor {
        crate::app::module::script_api::descriptor_for_node(self.node_data(), self.get_type(), DMX_SCRIPT_METHODS)
    }

    fn engine_call_script_method(
        &mut self,
        ctx: &mut ProcessCtx,
        method: &str,
        args: &[ParamValue],
    ) -> Result<bool, String> {
        if let Some(result) = self.capture_script_output(ctx, method, args) {
            result?;
            return Ok(true);
        }
        self.base.engine_call_script_method(ctx, method, args)
    }

    fn on_param_change(&mut self, ctx: &mut ProcessCtx, param: NodeId, old_value: ParamValue) {
        if let Some(snapshot) = ctx.tree_snapshot_arc() {
            self.base
                .emit_script_param_callback(ctx, snapshot.as_ref(), param, &old_value);
        }
        self.on_param_change_inner(ctx, param);
    }

    fn on_effective_enabled_changed(&mut self, ctx: &mut ProcessCtx, enabled: bool) {
        if enabled {
            self.continuity.restart_from_authored();
            self.transport_dirty = true;
            self.request_service();
        } else {
            self.clear_output();
            self.dirty_channels.clear();
            self.stop_transport();
            self.last_transport_config = None;
            self.transport_dirty = false;
            self.retry_at = None;
            if let Some(wake) = &self.wake {
                wake.cancel_deadline();
            }
            if self.protocol() == DmxProtocol::Usb {
                self.request_service();
            }
            self.base.set_connected(ctx, false);
        }
    }
}

pub(crate) fn parse_destination(
    value: &str,
    default_port: u16,
    protocol: DmxProtocol,
) -> Result<Option<SocketAddr>, String> {
    let value = value.trim();
    if value.is_empty() {
        return match protocol {
            DmxProtocol::ArtNet => Err("Art-Net destination cannot be empty".to_string()),
            DmxProtocol::Sacn => Ok(None),
            DmxProtocol::Usb => Err("USB DMX has no network destination".into()),
        };
    }
    value
        .parse::<SocketAddr>()
        .or_else(|_| {
            value
                .parse::<IpAddr>()
                .map(|address| SocketAddr::new(address, default_port))
        })
        .map(Some)
        .map_err(|_| "DMX destination must be an IP address with an optional port".to_string())
}

pub(crate) fn script_set_channel(args: &[ParamValue]) -> Result<DmxCommandRequest, String> {
    if args.len() != 2 {
        return Err("setChannel expects channel and value".to_string());
    }
    if args.iter().any(|value| matches!(value, ParamValue::Str(text) | ParamValue::File(text) | ParamValue::Enum(text) if text.len() > 32)) {
        return Err("setChannel numeric text exceeds 32 bytes".into());
    }
    let channel = args[0]
        .as_int()
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| (1..=DMX_SLOT_COUNT as u16).contains(value))
        .ok_or_else(|| "setChannel channel must be between 1 and 512".to_string())?;
    let value = args[1]
        .as_int()
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| "setChannel value must be between 0 and 255".to_string())?;
    Ok(DmxCommandRequest::SetChannel { channel, value })
}

pub(crate) fn script_send_frame(args: &[ParamValue]) -> Result<DmxCommandRequest, String> {
    if args.len() != 1 {
        return Err("sendFrame expects one byte array or JSON channel string".to_string());
    }
    let value = match &args[0] {
        ParamValue::Str(value) | ParamValue::File(value) | ParamValue::Enum(value) => value.as_str(),
        ParamValue::Bytes(slots) if slots.len() <= DMX_SLOT_COUNT => {
            return Ok(DmxCommandRequest::SendFrame { slots: slots.clone() });
        }
        _ => return Err("sendFrame expects up to 512 bytes or a JSON channel string".into()),
    };
    parse_slots_json(value).map(|slots| DmxCommandRequest::SendFrame { slots })
}

pub(crate) fn script_set_channels(args: &[ParamValue]) -> Result<DmxCommandRequest, String> {
    if args.len() != 2 {
        return Err("setChannels expects a starting channel and a byte array".into());
    }
    let channel = args[0]
        .as_int()
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| (1..=512).contains(value))
        .ok_or("setChannels start must be between 1 and 512")?;
    let slots = args[1].as_bytes().ok_or("setChannels expects a byte array")?;
    if slots.is_empty() || usize::from(channel - 1) + slots.len() > DMX_SLOT_COUNT {
        return Err("setChannels requires nonempty data contained within channels 1..512".into());
    }
    Ok(DmxCommandRequest::SetChannels {
        channel,
        slots: slots.to_vec(),
    })
}

pub(crate) fn script_blackout(args: &[ParamValue]) -> Result<DmxCommandRequest, String> {
    if !args.is_empty() {
        return Err("blackout does not accept arguments".to_string());
    }
    Ok(DmxCommandRequest::Blackout)
}

#[cfg(test)]
mod tests;
