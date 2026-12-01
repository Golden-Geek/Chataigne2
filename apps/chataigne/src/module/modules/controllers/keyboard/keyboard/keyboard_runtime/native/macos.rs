use super::{
    hid_keys::keyboard_usage,
    physical::{Backend, Device, NATIVE_BATCH},
    *,
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_io_kit::{
    io_object_t, kIOHIDOptionsTypeSeizeDevice, kIOServicePlane, IOHIDDevice, IOHIDElement, IOHIDElementType,
    IOHIDQueue, IOIteratorNext, IOObjectRelease, IORegistryEntryCopyPath, IORegistryEntryGetRegistryEntryID,
    IOServiceGetMatchingServices, IOServiceMatching,
};

const GENERIC_DESKTOP: u32 = 1;
const KEYBOARD_PAGE: u32 = 7;

pub(super) struct Mac;

struct IoObject(io_object_t);

impl Drop for IoObject {
    fn drop(&mut self) {
        IOObjectRelease(self.0);
    }
}

pub(super) struct Endpoint {
    device: CFRetained<IOHIDDevice>,
    registry_id: u64,
}

impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        self.registry_id == other.registry_id
    }
}

impl Eq for Endpoint {}

pub(super) struct Reader {
    device: CFRetained<IOHIDDevice>,
    queue: Option<CFRetained<IOHIDQueue>>,
    options: u32,
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            queue.stop();
        }
        self.device.close(self.options);
    }
}

impl Backend for Mac {
    type Endpoint = Endpoint;
    type Reader = Reader;

    fn discover(&self) -> Result<Vec<Device<Endpoint>>, String> {
        // The matching dictionary is consumed by IOKit and the iterator owns each returned reference.
        let matching = unsafe { IOServiceMatching(c"IOHIDDevice".as_ptr()) }
            .ok_or("Could not create the macOS HID service query.")?;
        let matching = unsafe { CFRetained::cast_unchecked::<CFDictionary>(matching) };
        let mut iterator = 0;
        if unsafe { IOServiceGetMatchingServices(0, Some(matching), &mut iterator) } != 0 {
            return Err("Could not enumerate macOS HID devices.".into());
        }
        let mut keyboards = Vec::new();
        if iterator == 0 {
            return Ok(keyboards);
        }
        let iterator = IoObject(iterator);
        let mut service_plane = [0; 128];
        for (byte, character) in kIOServicePlane.to_bytes().iter().zip(&mut service_plane) {
            *character = *byte as std::ffi::c_char;
        }
        for _ in 0..1024 {
            let service = IOIteratorNext(iterator.0);
            if service == 0 {
                break;
            }
            let service = IoObject(service);
            let Some(device) = IOHIDDevice::new(None, service.0) else {
                continue;
            };
            if !device.conforms_to(GENERIC_DESKTOP, 6) && !device.conforms_to(GENERIC_DESKTOP, 7) {
                continue;
            }
            let mut registry_id = 0;
            if unsafe { IORegistryEntryGetRegistryEntryID(service.0, &mut registry_id) } != 0 {
                continue;
            }
            let Some(path) = (unsafe { IORegistryEntryCopyPath(service.0, &mut service_plane) }) else {
                continue;
            };
            let path = path.to_string();
            let label = property(&device, "Product");
            let variant_id = format!(
                "mac:{path}:{}:{}:{}",
                property(&device, "VendorID"),
                property(&device, "ProductID"),
                property(&device, "SerialNumber")
            );
            if variant_id.len() > MAX_DEVICE_TEXT || label.len() > MAX_DEVICE_TEXT {
                continue;
            }
            if keyboards.len() == MAX_DEVICES {
                return Err("macOS keyboard catalog exceeds 64 devices.".into());
            }
            let dedicated = !device.conforms_to(GENERIC_DESKTOP, 2);
            keyboards.push(Device {
                description: DiscoveredKeyboardDevice {
                    index: 0,
                    variant_id,
                    label: if label.is_empty() { "Keyboard".into() } else { label },
                    details: path,
                },
                endpoint: Endpoint { device, registry_id },
                dedicated,
            });
        }
        Ok(keyboards)
    }

    fn open(&self, endpoint: &Endpoint, exclusive: bool) -> Result<Reader, String> {
        let options = if exclusive { kIOHIDOptionsTypeSeizeDevice } else { 0 };
        let device = endpoint.device.clone();
        let result = device.open(options);
        if result != 0 {
            return Err(format!(
                "macOS could not open the selected keyboard ({result:#x}). Check Input Monitoring permission."
            ));
        }
        let mut reader = Reader {
            device,
            queue: None,
            options,
        };
        let elements = unsafe { reader.device.matching_elements(None, 0) }
            .ok_or("The selected macOS keyboard did not expose key elements.")?;
        // IOHIDDeviceCopyMatchingElements returns an array of IOHIDElement references.
        let elements = unsafe { elements.cast_unchecked::<IOHIDElement>() };
        let queue =
            IOHIDQueue::new(None, &reader.device, 512, 0).ok_or("Could not create the macOS keyboard event queue.")?;
        let mut supported = false;
        for element in elements.iter() {
            let element_type = element.r#type().0;
            if (IOHIDElementType::Input_Misc.0..=IOHIDElementType::Input_ScanCodes.0).contains(&element_type)
                && element.usage_page() == KEYBOARD_PAGE
            {
                supported = true;
                queue.add_element(&element);
            }
        }
        if !supported {
            return Err("The selected macOS keyboard has no readable key elements.".into());
        }
        queue.start();
        reader.queue = Some(queue);
        Ok(reader)
    }

    fn read(&self, reader: &mut Reader) -> Result<Vec<KeyboardInputEvent>, String> {
        let mut events = Vec::new();
        for _ in 0..NATIVE_BATCH {
            let Some(value) = reader.queue.as_ref().and_then(|queue| queue.next_value()) else {
                break;
            };
            if let Some(key) = u16::try_from(value.element().usage()).ok().and_then(keyboard_usage) {
                events.push(KeyboardInputEvent::KeyChanged {
                    key,
                    pressed: value.integer_value() != 0,
                });
            }
        }
        Ok(events)
    }
}

fn property(device: &IOHIDDevice, name: &str) -> String {
    device
        .property(&CFString::from_str(name))
        .map_or_else(String::new, |value| {
            if let Some(text) = value.downcast_ref::<CFString>() {
                text.to_string()
            } else {
                value
                    .downcast_ref::<CFNumber>()
                    .and_then(CFNumber::as_i64)
                    .map_or_else(String::new, |value| value.to_string())
            }
        })
}
