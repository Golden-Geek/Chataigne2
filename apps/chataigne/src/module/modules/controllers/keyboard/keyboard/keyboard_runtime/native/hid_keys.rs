use super::KeyboardKey;

pub(super) fn keyboard_usage(usage: u16) -> Option<KeyboardKey> {
    use KeyboardKey::*;

    const LETTERS: [KeyboardKey; 26] = [
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z,
    ];
    const DIGITS: [KeyboardKey; 10] = [
        Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0,
    ];
    const FUNCTIONS: [KeyboardKey; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    const KEYPAD: [KeyboardKey; 10] = [
        Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, Numpad0,
    ];
    const MODIFIERS: [KeyboardKey; 8] = [
        LeftControl,
        LeftShift,
        LeftAlt,
        LeftMeta,
        RightControl,
        RightShift,
        RightAlt,
        RightMeta,
    ];

    Some(match usage {
        4..=29 => LETTERS[usize::from(usage - 4)],
        30..=39 => DIGITS[usize::from(usage - 30)],
        40 => Enter,
        41 => Escape,
        42 => Backspace,
        43 => Tab,
        44 => Space,
        45 => Minus,
        46 => Equal,
        47 => LeftBracket,
        48 => RightBracket,
        49 | 50 | 100 => BackSlash,
        51 => Semicolon,
        52 => Apostrophe,
        53 => Grave,
        54 => Comma,
        55 => Dot,
        56 => Slash,
        57 => CapsLock,
        58..=69 => FUNCTIONS[usize::from(usage - 58)],
        73 => Insert,
        74 => Home,
        75 => PageUp,
        76 => Delete,
        77 => End,
        78 => PageDown,
        79 => Right,
        80 => Left,
        81 => Down,
        82 => Up,
        84 => NumpadDivide,
        85 => NumpadMultiply,
        86 => NumpadSubtract,
        87 => NumpadAdd,
        88 => NumpadEnter,
        89..=98 => KEYPAD[usize::from(usage - 89)],
        99 => NumpadDecimal,
        224..=231 => MODIFIERS[usize::from(usage - 224)],
        _ => return None,
    })
}
