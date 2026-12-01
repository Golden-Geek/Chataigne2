use super::super::{DMX_SLOT_COUNT, settings::UsbConfig};
use super::{
    DmxFrame, DmxTransportConfig, OutputSession, ReceivePoll,
    input::{InputFrame, InputMetadata},
    worker::Endpoint,
};
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

const HEALTH_INTERVAL: Duration = Duration::from_secs(1);
const MAX_WIDGET_PAYLOAD: usize = 600;
const WIDGET_OVERHEAD: usize = 5;
const READ_SIZE: usize = MAX_WIDGET_PAYLOAD + WIDGET_OVERHEAD;
const START: u8 = 0x7e;
const END: u8 = 0xe7;
const RECEIVED_DMX: u8 = 5;
const RECEIVE_ON_CHANGE: u8 = 8;

mod anyma;
use anyma::Anyma;

pub(super) struct UsbEndpoint {
    device: UsbDevice,
    output: OutputSession,
    receiver: Option<WidgetReceiver>,
    health_at: Instant,
}

impl UsbEndpoint {
    pub(super) fn open(config: &DmxTransportConfig, output: OutputSession) -> Result<Self, String> {
        let (device, receiver) = match config.usb.as_ref().ok_or("USB DMX needs a device")? {
            UsbConfig::Serial { port_name, profile } => {
                let label = profile.output_label();
                let (port, receiver) = open_serial(port_name, label, config.receive_enabled)?;
                (UsbDevice::Serial { port, label }, receiver)
            }
            UsbConfig::Anyma { serial_number } => (UsbDevice::Anyma(Anyma::open(serial_number)?), None),
        };
        Ok(Self {
            device,
            output,
            receiver,
            health_at: Instant::now() + HEALTH_INTERVAL,
        })
    }
}

enum UsbDevice {
    Serial {
        port: Box<dyn SerialPort>,
        label: Option<u8>,
    },
    Anyma(Anyma),
}

impl UsbDevice {
    fn send(&mut self, slots: &[u8]) -> Result<(), String> {
        let payload = dmx_payload(slots);
        match self {
            Self::Serial {
                port,
                label: Some(label),
            } => write_widget(port, *label, &payload)
                .map_err(|error| format!("Failed to write USB DMX Pro frame: {error}")),
            Self::Serial { port, label: None } => write_open_dmx(port.as_mut(), &payload),
            Self::Anyma(device) => device.send(&payload[1..]),
        }
    }

    fn check_connection(&mut self, receiving: bool) -> Result<(), String> {
        match self {
            Self::Serial { port, .. } => {
                let queued = port
                    .bytes_to_read()
                    .map_err(|error| format!("USB DMX port disconnected: {error}"))?;
                if !receiving && queued > 0 {
                    port.clear(serialport::ClearBuffer::Input)
                        .map_err(|error| format!("Failed to clear unused USB DMX input: {error}"))?;
                }
                Ok(())
            }
            Self::Anyma(device) => device.check_connection(),
        }
    }
}

impl Endpoint for UsbEndpoint {
    fn send(&mut self, frame: &DmxFrame) -> Result<(), String> {
        if self.receiver.is_some() {
            return Err("USB DMX is configured for input".into());
        }
        let device = &mut self.device;
        self.output
            .send(frame, Instant::now(), &mut |slots, _| device.send(slots))
    }

    fn command_at(&self) -> Option<Instant> {
        Some(self.output.command_at(Instant::now()))
    }

    fn deadline(&self) -> Option<Instant> {
        Some(
            self.output
                .deadline(Instant::now())
                .map_or(self.health_at, |at| at.min(self.health_at)),
        )
    }

    fn service(&mut self) -> Result<(), String> {
        let now = Instant::now();
        if now >= self.health_at {
            self.device.check_connection(self.receiver.is_some())?;
            self.health_at = now + HEALTH_INTERVAL;
        }
        let device = &mut self.device;
        self.output.poll(now, &mut |slots, _| device.send(slots))?;
        Ok(())
    }

    fn receive(&mut self) -> Result<ReceivePoll, String> {
        let (UsbDevice::Serial { port, .. }, Some(receiver)) = (&mut self.device, &mut self.receiver) else {
            return Ok(ReceivePoll::Empty);
        };
        if let Some(result) = receiver.next() {
            return Ok(result);
        }
        let count = port
            .bytes_to_read()
            .map_err(|error| format!("Failed to check USB DMX input: {error}"))? as usize;
        if count == 0 {
            return Ok(ReceivePoll::Empty);
        }
        let mut bytes = [0; READ_SIZE];
        match port.read(&mut bytes[..count.min(READ_SIZE)]) {
            Ok(0) => Ok(ReceivePoll::Empty),
            Ok(count) => {
                receiver.buffer.extend_from_slice(&bytes[..count]);
                Ok(receiver.next().unwrap_or(ReceivePoll::Ignored))
            }
            Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                Ok(ReceivePoll::Empty)
            }
            Err(error) => Err(format!("Failed to read USB DMX: {error}")),
        }
    }
}

fn open_serial(
    port_name: &str,
    label: Option<u8>,
    receiving: bool,
) -> Result<(Box<dyn SerialPort>, Option<WidgetReceiver>), String> {
    let (baud, stop_bits) = if label.is_some() {
        (115_200, StopBits::One)
    } else {
        (250_000, StopBits::Two)
    };
    let mut port = serialport::new(port_name, baud)
        .data_bits(DataBits::Eight)
        .stop_bits(stop_bits)
        .parity(Parity::None)
        .flow_control(FlowControl::None)
        .timeout(Duration::from_millis(100))
        .open()
        .map_err(|error| format!("Failed to open USB DMX port {port_name}: {error}"))?;
    if label.is_none() {
        port.write_request_to_send(false)
            .map_err(|error| format!("Failed to configure Open DMX RTS: {error}"))?;
    }
    let receiver = if receiving {
        write_widget(port.as_mut(), RECEIVE_ON_CHANGE, &[0])
            .map_err(|error| format!("Failed to enable USB DMX input: {error}"))?;
        port.set_timeout(Duration::from_millis(2))
            .map_err(|error| error.to_string())?;
        Some(WidgetReceiver::new())
    } else {
        None
    };
    Ok((port, receiver))
}

fn dmx_payload(slots: &[u8]) -> [u8; DMX_SLOT_COUNT + 1] {
    let mut payload = [0; DMX_SLOT_COUNT + 1];
    payload[1..1 + slots.len()].copy_from_slice(slots);
    payload
}

fn write_open_dmx(port: &mut dyn SerialPort, payload: &[u8]) -> Result<(), String> {
    // At 250 kbaud a full frame takes about 23 ms. The output clock adds
    // headroom and the queue check avoids asserting break over a delayed write.
    if port.bytes_to_write().map_err(|error| error.to_string())? != 0 {
        return Err("Open DMX serial output did not drain before the next break".into());
    }
    port.set_break()
        .map_err(|error| format!("Failed to start Open DMX break: {error}"))?;
    wait_mark(Duration::from_micros(110));
    port.clear_break()
        .map_err(|error| format!("Failed to end Open DMX break: {error}"))?;
    wait_mark(Duration::from_micros(16));
    port.write_all(payload)
        .map_err(|error| format!("Failed to write Open DMX frame: {error}"))
}

fn wait_mark(duration: Duration) {
    let start = Instant::now();
    while start.elapsed() < duration {
        std::hint::spin_loop();
    }
}

fn write_widget(mut writer: impl Write, label: u8, payload: &[u8]) -> io::Result<()> {
    let mut packet = [0; READ_SIZE];
    let length = payload.len();
    let [low, high] = (length as u16).to_le_bytes();
    packet[..4].copy_from_slice(&[START, label, low, high]);
    packet[4..4 + length].copy_from_slice(payload);
    packet[4 + length] = END;
    writer.write_all(&packet[..length + WIDGET_OVERHEAD])
}

struct WidgetReceiver {
    buffer: Vec<u8>,
}

impl WidgetReceiver {
    fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(2 * READ_SIZE),
        }
    }

    fn next(&mut self) -> Option<ReceivePoll> {
        let start = self
            .buffer
            .iter()
            .position(|byte| *byte == START)
            .unwrap_or(self.buffer.len());
        drop(self.buffer.drain(..start));
        if self.buffer.len() < 4 {
            return None;
        }
        let length = u16::from_le_bytes([self.buffer[2], self.buffer[3]]) as usize;
        if length > MAX_WIDGET_PAYLOAD {
            self.buffer.remove(0);
            return Some(ReceivePoll::Invalid("Invalid USB DMX widget packet length"));
        }
        let end = 4 + length;
        if self.buffer.len() <= end {
            return None;
        }
        if self.buffer[end] != END {
            self.buffer.remove(0);
            return Some(ReceivePoll::Invalid("Invalid USB DMX widget end marker"));
        }
        let result = if self.buffer[1] == RECEIVED_DMX {
            decode_input(&self.buffer[4..end])
        } else {
            ReceivePoll::Ignored
        };
        drop(self.buffer.drain(..=end));
        Some(result)
    }
}

fn decode_input(payload: &[u8]) -> ReceivePoll {
    let [status, code, slots @ ..] = payload else {
        return ReceivePoll::Invalid("Incomplete USB DMX input frame");
    };
    if *status != 0 || slots.len() > DMX_SLOT_COUNT {
        return ReceivePoll::Invalid("USB DMX adapter reported invalid input");
    }
    if *code != 0 {
        return ReceivePoll::Ignored;
    }
    ReceivePoll::Frame(InputFrame {
        universe: 1,
        slots: slots.to_vec(),
        metadata: InputMetadata {
            sequence: None,
            priority: None,
            sources: Vec::new(),
            priorities: None,
            synchronized: false,
            stale: false,
        },
    })
}

#[cfg(test)]
mod tests;
