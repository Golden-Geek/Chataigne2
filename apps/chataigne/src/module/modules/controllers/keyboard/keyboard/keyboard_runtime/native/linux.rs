use super::{
    physical::{Backend, Device, NATIVE_BATCH},
    *,
};
use evdev::{EventSummary, KeyCode};
use std::{
    fs::{self, File},
    io::ErrorKind,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::PathBuf,
};

pub(super) struct Linux;

#[derive(PartialEq, Eq)]
pub(super) struct Endpoint {
    path: PathBuf,
    inode: u64,
}

impl Backend for Linux {
    type Endpoint = Endpoint;
    type Reader = evdev::Device;

    fn discover(&self) -> Result<Vec<Device<Endpoint>>, String> {
        let mut keyboards = Vec::new();
        for (path, device) in evdev::enumerate().take(1024) {
            let Some(keys) = device.supported_keys() else { continue };
            if !(keys.contains(KeyCode::KEY_ENTER) || keys.contains(KeyCode::KEY_KPENTER))
                || !(keys.contains(KeyCode::KEY_SPACE)
                    || keys.contains(KeyCode::KEY_KP1)
                    || keys.contains(KeyCode::KEY_F1))
            {
                continue;
            }
            let Ok(inode) = device_inode(&device) else { continue };
            let dedicated = !keys.contains(KeyCode::BTN_LEFT) && !keys.contains(KeyCode::BTN_TOUCH);
            let input_id = device.input_id();
            let physical = device.physical_path().filter(|value| !value.is_empty());
            let sysfs = path
                .file_name()
                .and_then(|name| fs::canonicalize(PathBuf::from("/sys/class/input").join(name)).ok());
            let location = physical.or_else(|| sysfs.as_deref().and_then(|path| path.to_str()));
            let Some(location) = location else { continue };
            let label = device.name().unwrap_or("Keyboard");
            let variant_id = format!(
                "linux:{}:{:04x}:{:04x}:{}:{location}:{label}",
                input_id.bus_type().0,
                input_id.vendor(),
                input_id.product(),
                device.unique_name().unwrap_or("")
            );
            if [variant_id.len(), label.len(), location.len()]
                .into_iter()
                .any(|length| length > MAX_DEVICE_TEXT)
            {
                continue;
            }
            if keyboards.len() == MAX_DEVICES {
                return Err("Linux keyboard catalog exceeds 64 devices.".into());
            }
            keyboards.push(Device {
                description: DiscoveredKeyboardDevice {
                    index: 0,
                    variant_id,
                    label: label.into(),
                    details: location.into(),
                },
                endpoint: Endpoint { path, inode },
                dedicated,
            });
        }
        Ok(keyboards)
    }

    fn open(&self, endpoint: &Endpoint, exclusive: bool) -> Result<Self::Reader, String> {
        let open = || -> std::io::Result<_> {
            let mut device = evdev::Device::open(&endpoint.path)?;
            // Verify the identity of the opened descriptor in case event numbers were reused.
            if device_inode(&device)? != endpoint.inode {
                return Err(std::io::Error::other("keyboard was replaced"));
            }
            device.set_nonblocking(true)?;
            if exclusive {
                device.grab()?;
            }
            Ok(device)
        };
        open().map_err(|error| format!("Linux could not open the selected keyboard: {error}"))
    }

    fn read(&self, device: &mut Self::Reader) -> Result<Vec<KeyboardInputEvent>, String> {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(Vec::new()),
            Err(error) => return Err(format!("Linux keyboard input stopped: {error}")),
        };
        let mut keys = Vec::new();
        for input in events {
            if let EventSummary::Key(_, code, value @ (0 | 1)) = input.destructure() {
                if let Some(key) = linux_key(code) {
                    if keys.len() == NATIVE_BATCH {
                        return Err("Linux keyboard input exceeded the native event batch.".into());
                    }
                    keys.push(KeyboardInputEvent::KeyChanged {
                        key,
                        pressed: value == 1,
                    });
                }
            }
        }
        Ok(keys)
    }
}

fn device_inode(device: &evdev::Device) -> std::io::Result<u64> {
    Ok(File::from(device.as_fd().try_clone_to_owned()?).metadata()?.ino())
}

fn linux_key(code: KeyCode) -> Option<KeyboardKey> {
    use KeyboardKey::*;
    const DIGITS: [KeyboardKey; 10] = [
        Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0,
    ];
    const TOP: [KeyboardKey; 10] = [Q, W, E, R, T, Y, U, I, O, P];
    const HOME: [KeyboardKey; 9] = [A, S, D, F, G, H, J, K, L];
    const BOTTOM: [KeyboardKey; 7] = [Z, X, C, V, B, N, M];
    const FUNCTIONS: [KeyboardKey; 10] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10];

    Some(match code {
        code if (KeyCode::KEY_1.0..=KeyCode::KEY_0.0).contains(&code.0) => {
            DIGITS[usize::from(code.0 - KeyCode::KEY_1.0)]
        }
        code if (KeyCode::KEY_Q.0..=KeyCode::KEY_P.0).contains(&code.0) => TOP[usize::from(code.0 - KeyCode::KEY_Q.0)],
        code if (KeyCode::KEY_A.0..=KeyCode::KEY_L.0).contains(&code.0) => HOME[usize::from(code.0 - KeyCode::KEY_A.0)],
        code if (KeyCode::KEY_Z.0..=KeyCode::KEY_M.0).contains(&code.0) => {
            BOTTOM[usize::from(code.0 - KeyCode::KEY_Z.0)]
        }
        code if (KeyCode::KEY_F1.0..=KeyCode::KEY_F10.0).contains(&code.0) => {
            FUNCTIONS[usize::from(code.0 - KeyCode::KEY_F1.0)]
        }
        KeyCode::KEY_F11 => F11,
        KeyCode::KEY_F12 => F12,
        KeyCode::KEY_ESC => Escape,
        KeyCode::KEY_SPACE => Space,
        KeyCode::KEY_ENTER => Enter,
        KeyCode::KEY_TAB => Tab,
        KeyCode::KEY_BACKSPACE => Backspace,
        KeyCode::KEY_UP => Up,
        KeyCode::KEY_DOWN => Down,
        KeyCode::KEY_LEFT => Left,
        KeyCode::KEY_RIGHT => Right,
        KeyCode::KEY_HOME => Home,
        KeyCode::KEY_END => End,
        KeyCode::KEY_PAGEUP => PageUp,
        KeyCode::KEY_PAGEDOWN => PageDown,
        KeyCode::KEY_INSERT => Insert,
        KeyCode::KEY_DELETE => Delete,
        KeyCode::KEY_LEFTCTRL => LeftControl,
        KeyCode::KEY_RIGHTCTRL => RightControl,
        KeyCode::KEY_LEFTSHIFT => LeftShift,
        KeyCode::KEY_RIGHTSHIFT => RightShift,
        KeyCode::KEY_LEFTALT => LeftAlt,
        KeyCode::KEY_RIGHTALT => RightAlt,
        KeyCode::KEY_LEFTMETA => LeftMeta,
        KeyCode::KEY_RIGHTMETA => RightMeta,
        KeyCode::KEY_CAPSLOCK => CapsLock,
        KeyCode::KEY_GRAVE => Grave,
        KeyCode::KEY_MINUS => Minus,
        KeyCode::KEY_EQUAL => Equal,
        KeyCode::KEY_LEFTBRACE => LeftBracket,
        KeyCode::KEY_RIGHTBRACE => RightBracket,
        KeyCode::KEY_BACKSLASH | KeyCode::KEY_102ND => BackSlash,
        KeyCode::KEY_SEMICOLON => Semicolon,
        KeyCode::KEY_APOSTROPHE => Apostrophe,
        KeyCode::KEY_COMMA => Comma,
        KeyCode::KEY_DOT => Dot,
        KeyCode::KEY_SLASH => Slash,
        KeyCode::KEY_KP0 => Numpad0,
        KeyCode::KEY_KP1 => Numpad1,
        KeyCode::KEY_KP2 => Numpad2,
        KeyCode::KEY_KP3 => Numpad3,
        KeyCode::KEY_KP4 => Numpad4,
        KeyCode::KEY_KP5 => Numpad5,
        KeyCode::KEY_KP6 => Numpad6,
        KeyCode::KEY_KP7 => Numpad7,
        KeyCode::KEY_KP8 => Numpad8,
        KeyCode::KEY_KP9 => Numpad9,
        KeyCode::KEY_KPPLUS => NumpadAdd,
        KeyCode::KEY_KPMINUS => NumpadSubtract,
        KeyCode::KEY_KPASTERISK => NumpadMultiply,
        KeyCode::KEY_KPSLASH => NumpadDivide,
        KeyCode::KEY_KPDOT => NumpadDecimal,
        KeyCode::KEY_KPENTER => NumpadEnter,
        _ => return None,
    })
}
