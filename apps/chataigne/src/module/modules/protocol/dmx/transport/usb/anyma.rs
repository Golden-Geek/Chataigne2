use nusb::{
    MaybeFuture,
    transfer::{ControlIn, ControlOut, ControlType, Recipient},
};
use std::time::Duration;

const VID: u16 = 0x16c0;
const PID: u16 = 0x05dc;
const SET_CHANNEL_RANGE: u8 = 2;
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct Anyma(nusb::Interface);

impl Anyma {
    pub(super) fn open(serial: &str) -> Result<Self, String> {
        let mut devices = nusb::list_devices()
            .wait()
            .map_err(|error| format!("Failed to enumerate USB DMX devices: {error}"))?
            .filter(|device| device.vendor_id() == VID && device.product_id() == PID)
            .filter(|device| {
                // This VID/PID is shared by other V-USB devices. Identify uDMX
                // through its product descriptor before sending vendor requests.
                device
                    .get_product_string()
                    .wait()
                    .ok()
                    .flatten()
                    .is_some_and(|product| product.eq_ignore_ascii_case("uDMX"))
                    && (serial.is_empty()
                        || device.get_serial_number_string().wait().ok().flatten().as_deref() == Some(serial))
            });
        let device = devices.next().ok_or("No matching Anyma uDMX device found")?;
        if devices.next().is_some() {
            return Err("Multiple uDMX devices match. Specify the USB serial number of one interface.".into());
        }
        let device = device
            .open()
            .wait()
            .map_err(|error| format!("Failed to open uDMX: {error}"))?;
        let interface = device
            .claim_interface(0)
            .wait()
            .map_err(|error| format!("Failed to claim uDMX interface: {error}"))?;
        Ok(Self(interface))
    }

    pub(super) fn send(&self, slots: &[u8]) -> Result<(), String> {
        self.0
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request: SET_CHANNEL_RANGE,
                    value: slots.len() as u16,
                    index: 0,
                    data: slots,
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
            .map_err(|error| format!("Failed to write uDMX levels: {error}"))
    }

    pub(super) fn check_connection(&self) -> Result<(), String> {
        self.0
            .control_in(
                ControlIn {
                    control_type: ControlType::Standard,
                    recipient: Recipient::Device,
                    request: 0,
                    value: 0,
                    index: 0,
                    length: 2,
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
            .map(|_| ())
            .map_err(|error| format!("uDMX device disconnected: {error}"))
    }
}
