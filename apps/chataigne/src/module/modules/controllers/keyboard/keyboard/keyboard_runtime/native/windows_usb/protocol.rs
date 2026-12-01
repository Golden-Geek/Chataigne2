use super::super::hid_keys::keyboard_usage;
use super::{KeyboardInputEvent, KeyboardKey};
use std::{
    collections::BTreeSet,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};

const HEADER_SIZE: usize = 48;
const SETUP_TIMEOUT: Duration = Duration::from_secs(2);
const INTERRUPT_REPORT_SIZE: usize = 8;

pub(super) struct Keyboard {
    socket: TcpStream,
    device_id: u32,
    sequence: u32,
    endpoint: Endpoint,
    response: [u8; HEADER_SIZE + INTERRUPT_REPORT_SIZE],
    received: usize,
    request: [u8; HEADER_SIZE],
    sent: usize,
    pressed: BTreeSet<KeyboardKey>,
}

#[derive(Default)]
struct Endpoint {
    interface: u8,
    address: u8,
    configuration: u8,
}

pub(super) enum AttachError {
    Connect(String),
    Setup(String),
}

impl Keyboard {
    pub(super) fn attach(bus: &str, instance: &str, cancelled: &dyn Fn() -> bool) -> Result<Self, AttachError> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 3240));
        let socket = TcpStream::connect_timeout(&address, Duration::from_millis(500)).map_err(|error| {
            AttachError::Connect(format!("Could not connect to the local usbipd-win service: {error}"))
        })?;
        // Once import starts, Windows may have handed over the device even if setup fails.
        // The caller must not keep re-importing the same device on a timer.
        Self::attach_socket(socket, bus, instance, cancelled).map_err(AttachError::Setup)
    }

    fn attach_socket(
        mut socket: TcpStream,
        bus: &str,
        instance: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        socket.set_nonblocking(true).map_err(|error| error.to_string())?;
        let mut request = [0; 40];
        request[..4].copy_from_slice(&0x0111_8003_u32.to_be_bytes());
        request[8..8 + bus.len()].copy_from_slice(bus.as_bytes());
        let mut header = [0; 8];
        let mut description = [0; 312];
        {
            let mut handshake = Setup::new(&mut socket, cancelled);
            handshake.write(&request)?;
            handshake.read(&mut header)?;
            if be32(&header, 0) != 0x0111_0003 || be32(&header, 4) != 0 {
                return Err("usbipd-win could not attach the selected keyboard.".into());
            }
            handshake.read(&mut description)?;
        }
        let id = (be32(&description, 288) << 16) | be32(&description, 292);
        let identity = (hex_field(instance, "VID_"), hex_field(instance, "PID_"));
        let bus_length = description[256..288].iter().position(|&byte| byte == 0).unwrap_or(32);
        if &description[256..256 + bus_length] != bus.as_bytes()
            || identity != (Some(be16(&description, 300)), Some(be16(&description, 302)))
        {
            return Err("usbipd-win returned a different USB device.".into());
        }
        let mut keyboard = Self {
            socket,
            device_id: id,
            sequence: 0,
            endpoint: Endpoint::default(),
            response: [0; HEADER_SIZE + INTERRUPT_REPORT_SIZE],
            received: 0,
            request: [0; HEADER_SIZE],
            sent: 0,
            pressed: BTreeSet::new(),
        };
        let mut header = [0; 9];
        if keyboard.control(0x80, 6, 0x0200, 0, &mut header, cancelled)? != header.len() {
            return Err("The USB keyboard configuration header is incomplete.".into());
        }
        let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
        if !(header.len()..=16384).contains(&length) {
            return Err("The USB keyboard configuration has an invalid size.".into());
        }
        let mut config = vec![0; length];
        if keyboard.control(0x80, 6, 0x0200, 0, &mut config, cancelled)? != length {
            return Err("The USB keyboard configuration is incomplete.".into());
        }
        let endpoint =
            keyboard_endpoint(&config).ok_or("The selected USB device has no supported boot-keyboard interface.")?;
        keyboard
            .control(0, 9, endpoint.configuration.into(), 0, &mut [], cancelled)
            .map_err(|error| format!("Could not configure the USB keyboard: {error}"))?;
        keyboard
            .control(0x21, 0x0b, 0, endpoint.interface.into(), &mut [], cancelled)
            .map_err(|error| format!("Could not set USB keyboard boot protocol: {error}"))?;
        keyboard.endpoint = endpoint;
        if cancelled() {
            return Err("USB keyboard capture cancelled.".into());
        }
        keyboard.next_report();
        Ok(keyboard)
    }

    fn control(
        &mut self,
        kind: u8,
        command: u8,
        value: u16,
        index: u16,
        buffer: &mut [u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<usize, String> {
        let input = kind & 0x80 != 0;
        let mut fields = [kind, command, 0, 0, 0, 0, 0, 0];
        fields[2..4].copy_from_slice(&value.to_le_bytes());
        fields[4..6].copy_from_slice(&index.to_le_bytes());
        fields[6..8].copy_from_slice(&(buffer.len() as u16).to_le_bytes());
        let request = self.submit(input, 0, buffer.len(), fields);
        let mut header = [0; HEADER_SIZE];
        let mut setup = Setup::new(&mut self.socket, cancelled);
        setup.write(&request)?;
        setup.read(&mut header)?;
        let len = response_length(&header, self.sequence, buffer.len())?;
        if input {
            setup.read(&mut buffer[..len])?;
        }
        Ok(len)
    }

    fn submit(&mut self, input: bool, endpoint: u8, length: usize, setup: [u8; 8]) -> [u8; HEADER_SIZE] {
        self.sequence = self.sequence.wrapping_add(1);
        let mut request = [0; HEADER_SIZE];
        let fields = [
            1,
            self.sequence,
            self.device_id,
            u32::from(input),
            u32::from(endpoint),
            0,
            length as u32,
        ];
        for (offset, field) in request.chunks_exact_mut(4).zip(fields) {
            offset.copy_from_slice(&field.to_be_bytes());
        }
        request[40..48].copy_from_slice(&setup);
        request
    }

    fn next_report(&mut self) {
        self.request = self.submit(true, self.endpoint.address, INTERRUPT_REPORT_SIZE, [0; 8]);
        self.sent = 0;
        self.received = 0;
    }

    pub(super) fn poll(&mut self) -> Result<Vec<KeyboardInputEvent>, String> {
        while self.sent < self.request.len() {
            match self.socket.write(&self.request[self.sent..]) {
                Ok(0) => return Err("The USB keyboard disconnected.".into()),
                Ok(count) => self.sent += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(Vec::new()),
                Err(error) => return Err(format!("The USB keyboard request failed: {error}")),
            }
        }
        if !self.read_until(HEADER_SIZE)? {
            return Ok(Vec::new());
        }
        let len = response_length(&self.response, self.sequence, INTERRUPT_REPORT_SIZE)?;
        if !self.read_until(HEADER_SIZE + len)? {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if let Some(keys) = boot_keys(&self.response[HEADER_SIZE..HEADER_SIZE + len]) {
            // Release old keys before pressing replacements in the same HID report.
            events.extend(
                self.pressed
                    .difference(&keys)
                    .map(|&key| KeyboardInputEvent::KeyChanged { key, pressed: false }),
            );
            events.extend(
                keys.difference(&self.pressed)
                    .map(|&key| KeyboardInputEvent::KeyChanged { key, pressed: true }),
            );
            self.pressed = keys;
        }
        self.next_report();
        Ok(events)
    }

    fn read_until(&mut self, len: usize) -> Result<bool, String> {
        while self.received < len {
            match self.socket.read(&mut self.response[self.received..len]) {
                Ok(0) => return Err("The USB keyboard disconnected.".into()),
                Ok(count) => self.received += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(format!("The USB keyboard stopped responding: {error}")),
            }
        }
        Ok(true)
    }
}

struct Setup<'a> {
    socket: &'a mut TcpStream,
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}

impl<'a> Setup<'a> {
    fn new(socket: &'a mut TcpStream, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            socket,
            deadline: Instant::now() + SETUP_TIMEOUT,
            cancelled,
        }
    }

    fn read(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        let mut offset = 0;
        while offset < bytes.len() {
            self.check_deadline()?;
            let result = self.socket.read(&mut bytes[offset..]);
            offset += transfer_progress(result)?;
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mut offset = 0;
        while offset < bytes.len() {
            self.check_deadline()?;
            let result = self.socket.write(&bytes[offset..]);
            offset += transfer_progress(result)?;
        }
        Ok(())
    }

    fn check_deadline(&self) -> Result<(), String> {
        if (self.cancelled)() {
            return Err("USB keyboard capture cancelled.".into());
        }
        if Instant::now() >= self.deadline {
            return Err("USB keyboard setup timed out.".into());
        }
        Ok(())
    }
}

fn transfer_progress(result: std::io::Result<usize>) -> Result<usize, String> {
    match result {
        Ok(0) => Err("The USB keyboard disconnected during setup.".into()),
        Ok(count) => Ok(count),
        Err(error) if error.kind() == ErrorKind::WouldBlock => {
            thread::sleep(Duration::from_millis(5));
            Ok(0)
        }
        Err(error) => Err(format!("The USB keyboard setup failed: {error}")),
    }
}

fn response_length(header: &[u8], sequence: u32, limit: usize) -> Result<usize, String> {
    let length = be32(header, 24) as usize;
    if be32(header, 0) != 3 || be32(header, 4) != sequence || be32(header, 20) != 0 || length > limit {
        return Err("usbipd-win returned an invalid or failed keyboard transfer.".into());
    }
    Ok(length)
}

fn keyboard_endpoint(config: &[u8]) -> Option<Endpoint> {
    let header = config.get(..9)?;
    if header[0] != 9
        || header[1] != 2
        || header[5] == 0
        || config.len() != usize::from(u16::from_le_bytes([header[2], header[3]]))
    {
        return None;
    }
    let mut interfaces = BTreeSet::new();
    let mut keyboard_interface = None;
    let mut in_keyboard_interface = false;
    let mut endpoint = None;
    let mut offset = 9;
    while offset < config.len() {
        let length = usize::from(config[offset]);
        let descriptor = config.get(offset..offset + length)?;
        match *descriptor.get(1)? {
            4 => {
                if descriptor.len() < 9 || descriptor[3] != 0 || !interfaces.insert(descriptor[2]) {
                    return None;
                }
                in_keyboard_interface = match descriptor[5..8] {
                    [3, 1, 1] if keyboard_interface.is_none() => {
                        keyboard_interface = Some(descriptor[2]);
                        true
                    }
                    // Windows already confirmed that all HID collections on this USB device
                    // belong to the keyboard. Leave the media/system endpoints unused.
                    [3, 0, 0] => false,
                    _ => return None,
                };
            }
            5 if in_keyboard_interface
                && descriptor.len() >= 7
                && descriptor[2] & 0x80 != 0
                && descriptor[3] & 3 == 3 =>
            {
                let packet_size = u16::from_le_bytes([descriptor[4], descriptor[5]]) & 0x07ff;
                if endpoint.is_some() || descriptor[2] & 0x0f == 0 || packet_size < INTERRUPT_REPORT_SIZE as u16 {
                    return None;
                }
                endpoint = Some(descriptor[2] & 0x0f);
            }
            _ => {}
        }
        offset += length;
    }
    if interfaces.len() != usize::from(header[4]) {
        return None;
    }
    Some(Endpoint {
        interface: keyboard_interface?,
        address: endpoint?,
        configuration: header[5],
    })
}

fn boot_keys(report: &[u8]) -> Option<BTreeSet<KeyboardKey>> {
    if report.len() != INTERRUPT_REPORT_SIZE || report[2..].iter().any(|&code| (1..=3).contains(&code)) {
        return None;
    }
    let modifiers = (0..8).filter(|bit| report[0] & (1 << bit) != 0).map(|bit| 224 + bit);
    Some(
        modifiers
            .chain(report[2..].iter().copied().map(u16::from))
            .filter_map(keyboard_usage)
            .collect(),
    )
}

fn hex_field(value: &str, field: &str) -> Option<u16> {
    let (_, value) = value.split_once(field)?;
    u16::from_str_radix(value.get(..4)?, 16).ok()
}

fn be16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests;
