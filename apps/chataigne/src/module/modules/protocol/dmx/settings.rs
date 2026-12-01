use super::{DmxModule, DmxProtocol, universes};
use crate::app::module::{
    ModuleDataCapabilities,
    common::serial::{SerialDiscoveryRegistration, serial_port_name_for_variant, sync_serial_port_enum_options},
};
use golden_core::{
    node::{Node, NodeHandle, NodeId},
    parameter::{ParamValue, ParameterEnumOption},
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};
use std::time::{Duration, Instant};

pub(super) const USB_DISCOVERY_WARNING: &str = "dmx_usb_discovery";

pub(super) fn transport_options() -> Vec<ParameterEnumOption> {
    enum_options([
        ("usb", DmxProtocol::Usb.label()),
        ("artnet", DmxProtocol::ArtNet.label()),
        ("sacn", DmxProtocol::Sacn.label()),
    ])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UsbProfile {
    OpenDmx,
    Pro,
    DmxKingFirst,
    DmxKingSecond,
    Anyma,
}

impl UsbProfile {
    const ALL: [(Self, &'static str, &'static str); 5] = [
        (Self::OpenDmx, "open_dmx", "Open DMX USB / Compatible"),
        (Self::Pro, "pro", "DMX USB Pro / Compatible"),
        (Self::DmxKingFirst, "dmxking_first", "DMXking Enhanced · Port 1"),
        (Self::DmxKingSecond, "dmxking_second", "DMXking Enhanced · Port 2"),
        (Self::Anyma, "udmx", "Anyma uDMX / Compatible"),
    ];

    fn from_variant(value: &str) -> Self {
        Self::ALL
            .iter()
            .find(|(_, id, _)| *id == value)
            .map_or(Self::Pro, |(profile, _, _)| *profile)
    }

    pub(super) const fn can_receive(self) -> bool {
        matches!(self, Self::Pro)
    }

    const fn uses_serial_port(self) -> bool {
        !matches!(self, Self::Anyma)
    }

    pub(super) const fn output_label(self) -> Option<u8> {
        match self {
            Self::OpenDmx | Self::Anyma => None,
            Self::Pro => Some(6),
            Self::DmxKingFirst => Some(100),
            Self::DmxKingSecond => Some(101),
        }
    }
}

pub(super) fn usb_profile_options() -> Vec<ParameterEnumOption> {
    enum_options(UsbProfile::ALL.map(|(_, id, label)| (id, label)))
}

fn enum_options<const N: usize>(options: [(&str, &str); N]) -> Vec<ParameterEnumOption> {
    options
        .into_iter()
        .enumerate()
        .map(|(index, (id, label))| ParameterEnumOption {
            variant_id: id.into(),
            value: ParamValue::Enum(id.into()),
            label: label.into(),
            tags: Vec::new(),
            ordering: Some(index as i32),
        })
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum UsbConfig {
    Serial { port_name: String, profile: UsbProfile },
    Anyma { serial_number: String },
}

impl UsbConfig {
    pub(super) fn can_receive(&self) -> bool {
        matches!(
            self,
            Self::Serial {
                profile: UsbProfile::Pro,
                ..
            }
        )
    }
}

#[derive(Default)]
pub(super) struct UsbDiscovery {
    registration: Option<SerialDiscoveryRegistration>,
    version: Option<u64>,
    retry_at: Option<Instant>,
}

impl UsbDiscovery {
    pub(super) fn is_registered(&self) -> bool {
        self.registration.is_some() || self.retry_at.is_some()
    }
}

impl DmxModule {
    pub(super) fn protocol(&self) -> DmxProtocol {
        DmxProtocol::from_variant(self.transport_type.get_ref().as_str())
    }

    fn usb_profile(&self) -> UsbProfile {
        UsbProfile::from_variant(self.usb_profile.get_ref().as_str())
    }

    pub(super) fn usb_receiving(&self) -> bool {
        self.usb_profile().can_receive() && self.usb_receive.get()
    }

    pub(super) fn usb_config(&self) -> Result<Option<UsbConfig>, String> {
        let profile = self.usb_profile();
        if !profile.uses_serial_port() {
            let serial = self.usb_device_serial.get_ref().trim();
            if serial.len() > 256 {
                return Err("uDMX serial number exceeds 256 bytes".into());
            }
            return Ok(Some(UsbConfig::Anyma {
                serial_number: serial.to_string(),
            }));
        }
        let port = self.usb_port.get_ref().as_str();
        if port.len() > 1024 {
            return Err("USB DMX port name exceeds 1024 bytes".into());
        }
        Ok(serial_port_name_for_variant(port).map(|port_name| UsbConfig::Serial { port_name, profile }))
    }

    pub(super) fn active_configuration_contains(&self, id: NodeId) -> bool {
        id == self.transport_type.id()
            || match self.protocol() {
                DmxProtocol::Usb => {
                    let profile = self.usb_profile();
                    let device = if profile.uses_serial_port() {
                        self.usb_port.id()
                    } else {
                        self.usb_device_serial.id()
                    };
                    id == device
                        || id == self.usb_profile.id()
                        || (profile.can_receive() && id == self.usb_receive.id())
                }
                protocol => {
                    let (port, destination) = if protocol == DmxProtocol::ArtNet {
                        (self.listen_port.id(), self.destination.id())
                    } else {
                        (self.sacn_listen_port.id(), self.sacn_destination.id())
                    };
                    [
                        self.network_interface.id(),
                        self.receive_enabled.id(),
                        port,
                        destination,
                    ]
                    .contains(&id)
                }
            }
    }

    pub(super) fn sync_settings(&mut self, ctx: &mut ProcessCtx) {
        if !self.settings_dirty {
            return;
        }
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            self.request_service();
            return;
        };
        self.settings_dirty = false;
        let protocol = self.protocol();
        let usb = protocol == DmxProtocol::Usb;
        let receiving = if usb {
            self.usb_receiving()
        } else {
            self.receive_enabled.get()
        };
        let sending = !usb || !receiving;
        for (id, show) in [
            (self.usb_profile.id(), usb),
            (self.usb_port.id(), usb && self.usb_profile().uses_serial_port()),
            (
                self.usb_device_serial.id(),
                usb && !self.usb_profile().uses_serial_port(),
            ),
            (self.usb_receive.id(), usb && self.usb_profile().can_receive()),
            (self.network_interface.id(), !usb),
            (self.receive_enabled.id(), !usb),
            (self.listen_port.id(), protocol == DmxProtocol::ArtNet),
            (self.destination.id(), protocol == DmxProtocol::ArtNet),
            (self.sacn_listen_port.id(), protocol == DmxProtocol::Sacn),
            (self.sacn_destination.id(), protocol == DmxProtocol::Sacn),
            (self.priority.id(), protocol == DmxProtocol::Sacn),
            (self.dropped_frames.id(), receiving),
        ] {
            universes::set_visible(ctx, &snapshot, id, show);
        }
        if let Some(list) = universes::list_id(&snapshot, self.id()) {
            universes::set_visible(ctx, &snapshot, list, !usb);
        }
        self.base
            .set_data_capabilities(ctx, ModuleDataCapabilities::new(receiving, sending));
        if self.uses_serial_discovery() != self.usb_discovery.is_registered() {
            self.request_service();
        }
    }

    pub(super) fn service_usb_discovery(&mut self, ctx: &mut ProcessCtx) {
        if !self.uses_serial_discovery() {
            if self.usb_discovery.is_registered() {
                self.usb_discovery = UsbDiscovery::default();
                self.set_usb_discovery_warning(ctx, None);
            }
            return;
        }
        let Some(wake) = &self.wake else { return };
        if self.usb_discovery.registration.is_none() {
            if let Some(at) = self.usb_discovery.retry_at {
                let delay = at.saturating_duration_since(Instant::now());
                if !delay.is_zero() {
                    wake.later(delay);
                    return;
                }
            }
            match SerialDiscoveryRegistration::register(wake.notifier.clone()) {
                Ok(registration) => {
                    self.usb_discovery.registration = Some(registration);
                    self.usb_discovery.retry_at = None;
                }
                Err(error) => {
                    let delay = Duration::from_secs(1);
                    self.usb_discovery.retry_at = Some(Instant::now() + delay);
                    wake.later(delay);
                    self.set_usb_discovery_warning(ctx, Some(&error));
                    return;
                }
            }
        }
        let registration = self.usb_discovery.registration.as_ref().unwrap();
        let snapshot = registration.snapshot();
        if let Some(delay) = registration.retry_after() {
            wake.later(delay);
        }
        if self.usb_discovery.version != Some(snapshot.version) {
            self.usb_discovery.version = Some(snapshot.version);
            sync_serial_port_enum_options(ctx, self.usb_port.id(), snapshot.catalog);
            self.set_usb_discovery_warning(ctx, snapshot.error.as_deref());
        }
    }

    fn uses_serial_discovery(&self) -> bool {
        self.protocol() == DmxProtocol::Usb && self.usb_profile().uses_serial_port()
    }

    fn set_usb_discovery_warning(&self, ctx: &mut ProcessCtx, message: Option<&str>) {
        let Some(id) = self.base.connection_id() else { return };
        let connection = NodeHandle::new(id);
        if let Some(message) = message {
            connection.set_warning_with(ctx, Some(USB_DISCOVERY_WARNING), message, None);
        } else {
            connection.clear_warning(ctx, Some(USB_DISCOVERY_WARNING));
        }
    }
}

pub(super) fn configuration_nodes(
    snapshot: &ProcessTreeSnapshot,
    module: NodeId,
) -> Option<smallvec::SmallVec<[NodeId; 6]>> {
    let connection = snapshot.find_child_by_decl_id(module, "connection")?;
    let select = |name| snapshot.find_child_by_decl_id(connection, name);
    let transport = select("transport_type")?;
    let ParamValue::Enum(protocol) = snapshot.node(transport)?.param_value.as_ref()? else {
        return None;
    };
    let protocol = DmxProtocol::from_variant(protocol);
    let mut ids = smallvec::SmallVec::new();
    ids.push(transport);
    if protocol == DmxProtocol::Usb {
        let profile = select("usb_profile")?;
        let ParamValue::Enum(profile_variant) = snapshot.node(profile)?.param_value.as_ref()? else {
            return None;
        };
        let profile_kind = UsbProfile::from_variant(profile_variant);
        ids.push(profile);
        ids.push(select(if profile_kind.uses_serial_port() {
            "usb_port"
        } else {
            "usb_device_serial"
        })?);
        if profile_kind.can_receive() {
            ids.push(select("usb_receive")?);
        }
    } else {
        let (port, destination) = if protocol == DmxProtocol::ArtNet {
            ("listen_port", "destination")
        } else {
            ("sacn_listen_port", "sacn_destination")
        };
        ids.extend([
            select("network_interface")?,
            select("receive_enabled")?,
            select(port)?,
            select(destination)?,
            universes::list_id(snapshot, module)?,
        ]);
    }
    Some(ids)
}
