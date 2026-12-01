use super::super::frame::{ARTNET_MAX_UNIVERSE, SACN_MAX_UNIVERSE};
use super::super::settings::UsbConfig;
pub(crate) use super::input::InputFrame;
use crate::app::module::script_api::NativeCallbackPayload;
#[cfg(test)]
use golden_io::RetainedPayload;
use golden_io::RevisionGuard;
use std::{
    net::{IpAddr, SocketAddr},
    ops::Deref,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DmxProtocol {
    ArtNet,
    Sacn,
    Usb,
}
impl DmxProtocol {
    pub(crate) fn from_variant(value: &str) -> Self {
        match value {
            "sacn" => Self::Sacn,
            "usb" => Self::Usb,
            _ => Self::ArtNet,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ArtNet => "Art-Net",
            Self::Sacn => "sACN",
            Self::Usb => "USB",
        }
    }
    pub(crate) const fn default_port(self) -> u16 {
        match self {
            Self::ArtNet => 6454,
            Self::Sacn => sacn::proto::SACN_PORT,
            Self::Usb => 0,
        }
    }
    pub(crate) const fn maximum_universe(self) -> u16 {
        match self {
            Self::ArtNet => ARTNET_MAX_UNIVERSE,
            Self::Sacn => SACN_MAX_UNIVERSE,
            Self::Usb => 1,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DmxTransportConfig {
    pub protocol: DmxProtocol,
    pub source_id: [u8; 16],
    pub bind_ip: IpAddr,
    pub listen_port: u16,
    pub receive_enabled: bool,
    pub universe: u16,
    pub extra_universes: Vec<u16>,
    pub destination: Option<SocketAddr>,
    pub(in super::super) usb: Option<UsbConfig>,
}

impl DmxTransportConfig {
    pub(in super::super) fn universes(&self) -> impl Iterator<Item = u16> + '_ {
        std::iter::once(self.universe).chain(self.extra_universes.iter().copied())
    }

    pub(super) fn for_universe(&self, universe: u16) -> Self {
        Self {
            universe,
            extra_universes: Vec::new(),
            ..self.clone()
        }
    }

    pub(in super::super) fn can_send(&self) -> bool {
        self.usb.is_none() || !self.receive_enabled
    }
}

pub(super) enum ReceivePoll {
    Empty,
    Ignored,
    Invalid(&'static str),
    Frame(InputFrame),
}

#[derive(Debug)]
pub(crate) struct ReceivedFrame {
    pub frame: InputFrame,
    pub callback: NativeCallbackPayload,
    pub source: RevisionGuard,
}
impl Deref for ReceivedFrame {
    type Target = InputFrame;
    fn deref(&self) -> &InputFrame {
        &self.frame
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DmxWorkerEvent {
    Ready,
    Warning(String),
    InputLost,
    InputRecovered,
    Error(String),
    #[cfg(test)]
    Frame(RetainedPayload<ReceivedFrame>),
}
