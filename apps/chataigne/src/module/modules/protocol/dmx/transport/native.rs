use super::super::frame::DmxFrame;
use super::{
    DmxProtocol, DmxTransportConfig, InputFrame, OutputSessions, ReceivePoll, input::Receiver, worker::StopReason,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

// Whole UDP input avoids Windows WSAEMSGSIZE before protocol admission.
const UDP_PACKET_CAPACITY: usize = 65_536;

#[cfg(test)]
mod tests;

pub(super) struct WorkerEndpoint {
    socket: UdpSocket,
    receiver: Option<UdpSocket>,
    protocol: DmxProtocol,
    bind_ip: IpAddr,
    multicast: bool,
    input: BTreeMap<u16, Receiver>,
    pending: VecDeque<InputFrame>,
    sync_groups: Vec<u16>,
    packet: Box<[u8; UDP_PACKET_CAPACITY]>,
    output: OutputSessions,
    discovery: Option<Discovery>,
    origin: Instant,
}

impl WorkerEndpoint {
    pub(super) fn open(config: &DmxTransportConfig, output: impl Into<OutputSessions>) -> Result<Self, String> {
        let port = if config.protocol == DmxProtocol::ArtNet && config.receive_enabled {
            config.listen_port
        } else {
            0
        };
        let socket = UdpSocket::bind(SocketAddr::new(config.bind_ip, port))
            .map_err(|error| format!("failed to bind DMX output socket: {error}"))?;
        socket.set_nonblocking(true).map_err(|error| error.to_string())?;
        if config.protocol == DmxProtocol::ArtNet {
            socket.set_broadcast(true).map_err(|error| error.to_string())?;
        }
        let receiver = if config.protocol == DmxProtocol::Sacn {
            open_sacn_receiver(config)?
        } else {
            None
        };
        Ok(Self {
            socket,
            receiver,
            protocol: config.protocol,
            bind_ip: config.bind_ip,
            multicast: config.listen_port == sacn::proto::SACN_PORT,
            input: config
                .universes()
                .filter(|_| config.receive_enabled)
                .map(|universe| (universe, Receiver::new(&config.for_universe(universe))))
                .collect(),
            pending: VecDeque::new(),
            sync_groups: Vec::new(),
            packet: Box::new([0; UDP_PACKET_CAPACITY]),
            output: output.into(),
            discovery: (config.protocol == DmxProtocol::Sacn
                && config.destination.is_none()
                && !config.extra_universes.is_empty())
            .then(|| Discovery::new(config.bind_ip)),
            origin: Instant::now(),
        })
    }

    pub(super) fn send(&mut self, frame: &DmxFrame) -> Result<(), String> {
        let socket = &self.socket;
        let discovery = &mut self.discovery;
        let now = Instant::now();
        self.output
            .get(frame.universe)
            .ok_or("DMX output universe is unavailable")?
            .send(frame, now, &mut |bytes, destination| {
                send_universe(socket, discovery, frame.universe, now, bytes, destination)
            })
    }

    pub(super) fn command_at(&self, universe: u16) -> Option<Instant> {
        self.output
            .get(universe)
            .map(|session| session.command_at(Instant::now()))
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        self.output
            .iter()
            .filter_map(|(_, session)| session.deadline(now))
            .min()
    }

    pub(super) fn service(&mut self) -> Result<(), String> {
        let socket = &self.socket;
        let now = Instant::now();
        let discovery = &mut self.discovery;
        for (number, session) in self.output.iter() {
            session.poll(now, &mut |bytes, destination| {
                send_universe(socket, discovery, number, now, bytes, destination)
            })?;
        }
        Ok(())
    }

    pub(super) fn receive(&mut self) -> Result<ReceivePoll, String> {
        if self.input.is_empty() {
            return Ok(ReceivePoll::Empty);
        }
        if let Some(frame) = self.pending.pop_front() {
            return Ok(ReceivePoll::Frame(frame));
        }
        let now = self.origin.elapsed();
        for input in self.input.values_mut() {
            self.pending.extend(input.poll(now));
        }
        if let Some(frame) = self.pending.pop_front() {
            self.update_sync_groups()?;
            return Ok(ReceivePoll::Frame(frame));
        }
        let socket = match self.protocol {
            DmxProtocol::ArtNet => Some(&self.socket),
            DmxProtocol::Sacn => self.receiver.as_ref(),
            DmxProtocol::Usb => unreachable!("USB uses its own endpoint"),
        };
        let Some(socket) = socket else {
            return Ok(ReceivePoll::Empty);
        };
        let Some((length, from)) = read_datagram(socket, self.packet.as_mut())? else {
            return Ok(ReceivePoll::Empty);
        };
        let result = route_packet(
            self.protocol,
            &mut self.input,
            &mut self.pending,
            now,
            from,
            &self.packet[..length],
        );
        self.update_sync_groups()?;
        Ok(result)
    }

    fn update_sync_groups(&mut self) -> Result<(), String> {
        if !self.multicast {
            return Ok(());
        }
        let Some(socket) = self.receiver.as_ref() else {
            return Ok(());
        };
        let desired: BTreeSet<_> = self
            .input
            .values()
            .flat_map(Receiver::sync_groups)
            .filter(|number| !self.input.contains_key(number))
            .collect();
        update_memberships(&mut self.sync_groups, &desired, |universe, join| {
            membership(socket, self.bind_ip, universe, join)
        })
    }

    pub(super) fn shutdown(&mut self, reason: StopReason) {
        // Retirement retains this native slot. The engine never waits for these timed sends.
        if reason == StopReason::Interrupted {
            return;
        }
        let mut terminating = false;
        for (_, session) in self.output.iter() {
            terminating |= session.terminate();
        }
        if !terminating {
            return;
        }
        if let Some(discovery) = &mut self.discovery {
            discovery.announcing = false;
        }
        let limit = Instant::now() + Duration::from_millis(200);
        while let Some(deadline) = self.deadline() {
            if deadline > limit || Instant::now() >= limit {
                break;
            }
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            if Instant::now() >= limit {
                break;
            }
            if self.service().is_err() {
                break;
            }
        }
    }
}

fn read_datagram(socket: &UdpSocket, bytes: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, String> {
    match socket.recv_from(bytes) {
        Ok(datagram) => Ok(Some(datagram)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(format!("failed to receive DMX packet: {error}")),
    }
}

struct Discovery {
    destination: SocketAddr,
    active: BTreeSet<u16>,
    last_sent: Option<Instant>,
    announcing: bool,
}

impl Discovery {
    fn new(interface: IpAddr) -> Self {
        Self {
            destination: super::output::multicast(interface, sacn::proto::DISCOVERY_UNIVERSE),
            active: BTreeSet::new(),
            last_sent: None,
            announcing: true,
        }
    }

    fn announce(&mut self, socket: &UdpSocket, now: Instant, template: &[u8]) -> Result<(), String> {
        if !self.announcing
            || self.active.is_empty()
            || self
                .last_sent
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(10))
        {
            return Ok(());
        }
        let encoded: Vec<_> = self.active.iter().flat_map(|universe| universe.to_be_bytes()).collect();
        let mut packet = sacn::Packet::parse(template).map_err(|error| error.to_string())?;
        let sacn::packet::Payload::UniverseDiscovery(ref mut page) = packet.payload else {
            return Err("sACN discovery stream emitted an unexpected packet".into());
        };
        page.universes = sacn::packet::UniverseList::from_bytes(&encoded);
        let mut buffer = [0; sacn::packet::MAX_PACKET_SIZE];
        let size = packet.serialize(&mut buffer).map_err(|error| error.to_string())?;
        send(socket, &buffer[..size], self.destination)?;
        self.last_sent = Some(now);
        Ok(())
    }
}

fn send_universe(
    socket: &UdpSocket,
    discovery: &mut Option<Discovery>,
    universe: u16,
    now: Instant,
    bytes: &[u8],
    destination: Option<SocketAddr>,
) -> Result<(), String> {
    let destination = destination.expect("UDP output has a destination");
    if let Some(discovery) = discovery {
        if destination == discovery.destination {
            return discovery.announce(socket, now, bytes);
        }
        send(socket, bytes, destination)?;
        if discovery.announcing {
            discovery.active.insert(universe);
        }
        return Ok(());
    }
    send(socket, bytes, destination)
}

fn send(socket: &UdpSocket, bytes: &[u8], destination: SocketAddr) -> Result<(), String> {
    let length = socket
        .send_to(bytes, destination)
        .map_err(|error| format!("failed to submit DMX datagram: {error}"))?;
    if length != bytes.len() {
        return Err("DMX socket reported a partial datagram submission".into());
    }
    Ok(())
}

fn open_sacn_receiver(config: &DmxTransportConfig) -> Result<Option<UdpSocket>, String> {
    if !config.receive_enabled {
        return Ok(None);
    }
    let socket = UdpSocket::bind(SocketAddr::new(config.bind_ip, config.listen_port))
        .map_err(|error| format!("failed to bind sACN UDP socket: {error}"))?;
    socket.set_nonblocking(true).map_err(|error| error.to_string())?;
    if config.listen_port == sacn::proto::SACN_PORT {
        for universe in config.universes() {
            membership(&socket, config.bind_ip, universe, true)?;
        }
    }
    Ok(Some(socket))
}

fn membership(socket: &UdpSocket, bind_ip: IpAddr, universe: u16, join: bool) -> Result<(), String> {
    let result = match bind_ip {
        IpAddr::V4(interface) => {
            if join {
                socket.join_multicast_v4(&sacn::ipv4_multicast(universe), &interface)
            } else {
                socket.leave_multicast_v4(&sacn::ipv4_multicast(universe), &interface)
            }
        }
        IpAddr::V6(_) => {
            if join {
                socket.join_multicast_v6(&sacn::ipv6_multicast(universe), 0)
            } else {
                socket.leave_multicast_v6(&sacn::ipv6_multicast(universe), 0)
            }
        }
    };
    result.map_err(|error| format!("failed to update sACN multicast membership: {error}"))
}

#[cfg(test)]
fn reconcile_memberships(
    joined: &mut Vec<u16>,
    desired: &[u16],
    data_universe: u16,
    update: impl FnMut(u16, bool) -> Result<(), String>,
) -> Result<(), String> {
    if desired.len() > super::input::MAX_SOURCES {
        return Err("sACN sync membership limit exceeded".into());
    }
    let desired = desired
        .iter()
        .copied()
        .filter(|&universe| universe != data_universe)
        .collect();
    update_memberships(joined, &desired, update)
}

fn update_memberships(
    joined: &mut Vec<u16>,
    desired: &BTreeSet<u16>,
    mut update: impl FnMut(u16, bool) -> Result<(), String>,
) -> Result<(), String> {
    for index in (0..joined.len()).rev() {
        let universe = joined[index];
        if !desired.contains(&universe) {
            update(universe, false)?;
            joined.remove(index);
        }
    }
    for &universe in desired {
        if !joined.contains(&universe) {
            update(universe, true)?;
            joined.push(universe);
        }
    }
    Ok(())
}

fn route_packet(
    protocol: DmxProtocol,
    inputs: &mut BTreeMap<u16, Receiver>,
    pending: &mut VecDeque<InputFrame>,
    now: Duration,
    from: SocketAddr,
    bytes: &[u8],
) -> ReceivePoll {
    if inputs.len() == 1 {
        return inputs.first_entry().unwrap().get_mut().handle(now, from, bytes);
    }
    let universe = match protocol {
        DmxProtocol::ArtNet if bytes.len() <= 1024 => match artnet_protocol::ArtCommand::from_buffer(bytes) {
            Ok(artnet_protocol::ArtCommand::Output(frame)) => Some(u16::from(frame.port_address) + 1),
            Ok(artnet_protocol::ArtCommand::Sync) => None,
            Ok(_) => return ReceivePoll::Ignored,
            Err(_) => return ReceivePoll::Invalid("Invalid Art-Net packet"),
        },
        DmxProtocol::Sacn if bytes.len() <= 1144 => match sacn::Packet::parse(bytes) {
            Ok(packet) => match packet.payload {
                sacn::packet::Payload::Data(data) => Some(data.universe),
                sacn::packet::Payload::Sync(_) => None,
                _ => return ReceivePoll::Ignored,
            },
            Err(_) => return ReceivePoll::Invalid("Invalid sACN packet"),
        },
        _ => return ReceivePoll::Invalid("Oversized network DMX packet"),
    };
    if let Some(universe) = universe {
        return inputs
            .get_mut(&universe)
            .map_or(ReceivePoll::Ignored, |input| input.handle(now, from, bytes));
    }
    let mut result = ReceivePoll::Ignored;
    for input in inputs.values_mut() {
        match input.handle(now, from, bytes) {
            ReceivePoll::Frame(frame) => pending.push_back(frame),
            ReceivePoll::Invalid(error) => result = ReceivePoll::Invalid(error),
            _ => {}
        }
    }
    pending.pop_front().map_or(result, ReceivePoll::Frame)
}
