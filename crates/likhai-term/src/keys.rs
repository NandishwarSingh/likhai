//! From the window's keys to Ghostty's.

use libghostty_vt::key::{Key, Mods as GhosttyMods};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub cmd: bool,
}

impl Mods {
    pub(crate) fn ghostty(self) -> GhosttyMods {
        let mut mods = GhosttyMods::empty();
        for (held, flag) in [
            (self.shift, GhosttyMods::SHIFT),
            (self.alt, GhosttyMods::ALT),
            (self.ctrl, GhosttyMods::CTRL),
            (self.cmd, GhosttyMods::SUPER),
        ] {
            if held {
                mods |= flag;
            }
        }
        mods
    }
}

/// A key as the window names it: `a`, `1`, `[`, `enter`, `up`, `f5`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPress {
    pub key: String,
    /// What it types, if anything.
    pub text: Option<String>,
    pub mods: Mods,
    pub repeat: bool,
}

/// Ghostty's name for a key and what it types without Shift.
pub(crate) fn named(key: &str) -> Option<(Key, char)> {
    const LETTERS: [Key; 26] = [
        Key::A,
        Key::B,
        Key::C,
        Key::D,
        Key::E,
        Key::F,
        Key::G,
        Key::H,
        Key::I,
        Key::J,
        Key::K,
        Key::L,
        Key::M,
        Key::N,
        Key::O,
        Key::P,
        Key::Q,
        Key::R,
        Key::S,
        Key::T,
        Key::U,
        Key::V,
        Key::W,
        Key::X,
        Key::Y,
        Key::Z,
    ];
    const DIGITS: [Key; 10] = [
        Key::Digit0,
        Key::Digit1,
        Key::Digit2,
        Key::Digit3,
        Key::Digit4,
        Key::Digit5,
        Key::Digit6,
        Key::Digit7,
        Key::Digit8,
        Key::Digit9,
    ];
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = c.to_ascii_lowercase();
        let known = match c {
            'a'..='z' => LETTERS[usize::from(c as u8 - b'a')],
            '0'..='9' => DIGITS[usize::from(c as u8 - b'0')],
            ' ' => Key::Space,
            '`' => Key::Backquote,
            '\\' => Key::Backslash,
            '[' => Key::BracketLeft,
            ']' => Key::BracketRight,
            ',' => Key::Comma,
            '=' => Key::Equal,
            '-' => Key::Minus,
            '.' => Key::Period,
            '\'' => Key::Quote,
            ';' => Key::Semicolon,
            '/' => Key::Slash,
            _ => Key::Unidentified,
        };
        return Some((known, c));
    }
    let known = match key {
        "space" => return Some((Key::Space, ' ')),
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "escape" => Key::Escape,
        "up" => Key::ArrowUp,
        "down" => Key::ArrowDown,
        "left" => Key::ArrowLeft,
        "right" => Key::ArrowRight,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "insert" => Key::Insert,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    };
    Some((known, '\0'))
}
