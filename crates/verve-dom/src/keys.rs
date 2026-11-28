//! The names a key goes by, in one place: the US keyboard layout (a character and the `code` of
//! the key that types it, and the pairs Shift changes), Electron's key words (`Left`, `Esc`,
//! `Return`) and the modifiers' spellings.
//!
//! Three tables read from here: GPUI's keystrokes become a page's `key` and `code`
//! (`verve-gpui`'s keymap), an accelerator string becomes a `code`, and `sendInputEvent`'s key
//! codes become a [`Key`](crate::Key). A page's own `key` strings are matched where they are used.

/// The characters a US keyboard types on the keys that are not letters, as `(unshifted, shifted,
/// code)`.
const PAIRS: &[(char, char, &str)] = &[
    ('0', ')', "Digit0"),
    ('1', '!', "Digit1"),
    ('2', '@', "Digit2"),
    ('3', '#', "Digit3"),
    ('4', '$', "Digit4"),
    ('5', '%', "Digit5"),
    ('6', '^', "Digit6"),
    ('7', '&', "Digit7"),
    ('8', '*', "Digit8"),
    ('9', '(', "Digit9"),
    (';', ':', "Semicolon"),
    ('=', '+', "Equal"),
    (',', '<', "Comma"),
    ('-', '_', "Minus"),
    ('.', '>', "Period"),
    ('/', '?', "Slash"),
    ('`', '~', "Backquote"),
    ('[', '{', "BracketLeft"),
    ('\\', '|', "Backslash"),
    (']', '}', "BracketRight"),
    ('\'', '"', "Quote"),
];

const LETTERS: [&str; 26] = [
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL",
    "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX",
    "KeyY", "KeyZ",
];

const FUNCTION: [&str; 24] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15",
    "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
];

/// The `code` of the US-layout key that types `c`, and whether it takes Shift to: a letter of
/// either case is not counted as shifted, since a letter's case is not a different key.
pub fn typed_by(c: char) -> Option<(&'static str, bool)> {
    if c.is_ascii_alphabetic() {
        let at = usize::from(c.to_ascii_uppercase() as u8 - b'A');
        return Some((LETTERS[at], false));
    }
    PAIRS.iter().find_map(|&(plain, shifted, code)| {
        if c == plain {
            Some((code, false))
        } else {
            (c == shifted).then_some((code, true))
        }
    })
}

/// The `code` of the US-layout key that makes `c`, shifted or not; empty for a character no key
/// of that layout makes.
pub fn code_of(c: char) -> &'static str {
    typed_by(c).map_or("", |(code, _)| code)
}

/// The character `c` makes with Shift held on a US keyboard.
pub fn shifted(c: char) -> char {
    if c.is_ascii_lowercase() {
        return c.to_ascii_uppercase();
    }
    PAIRS
        .iter()
        .find(|(plain, ..)| *plain == c)
        .map_or(c, |&(_, shifted, _)| shifted)
}

/// The symbols a US keyboard types with Shift, each with the code of the key that types it.
pub fn shifted_symbols() -> impl Iterator<Item = (char, &'static str)> {
    PAIRS.iter().map(|&(_, shifted, code)| (shifted, code))
}

/// The code of function key `number` (`F1` to `F24`).
pub fn function_code(number: usize) -> Option<&'static str> {
    FUNCTION.get(number.wrapping_sub(1)).copied()
}

/// The keys of editing and moving, as Electron spells them and as GPUI's lower-case names are:
/// `(name, code)`.
const EDITING: &[(&str, &str)] = &[
    ("Space", "Space"),
    ("Tab", "Tab"),
    ("Backspace", "Backspace"),
    ("Delete", "Delete"),
    ("Insert", "Insert"),
    ("Enter", "Enter"),
    ("Up", "ArrowUp"),
    ("Down", "ArrowDown"),
    ("Left", "ArrowLeft"),
    ("Right", "ArrowRight"),
    ("Home", "Home"),
    ("End", "End"),
    ("PageUp", "PageUp"),
    ("PageDown", "PageDown"),
    ("Escape", "Escape"),
];

/// Electron's other spellings of two of them.
const ALIASES: &[(&str, &str)] = &[("Return", "Enter"), ("Esc", "Escape")];

/// The keys only an accelerator names: the lock, volume, media and numpad-operator keys.
const ACCELERATOR_ONLY: &[(&str, &str)] = &[
    ("CapsLock", "CapsLock"),
    ("NumLock", "NumLock"),
    ("ScrollLock", "ScrollLock"),
    ("VolumeUp", "AudioVolumeUp"),
    ("VolumeDown", "AudioVolumeDown"),
    ("VolumeMute", "AudioVolumeMute"),
    ("MediaNextTrack", "MediaTrackNext"),
    ("MediaPreviousTrack", "MediaTrackPrevious"),
    ("MediaStop", "MediaStop"),
    ("MediaPlayPause", "MediaPlayPause"),
    ("PrintScreen", "PrintScreen"),
    ("NumDec", "NumpadDecimal"),
    ("NumAdd", "NumpadAdd"),
    ("NumSub", "NumpadSubtract"),
    ("NumMult", "NumpadMultiply"),
    ("NumDiv", "NumpadDivide"),
];

fn find(tables: &[&[(&str, &'static str)]], name: &str, exact: bool) -> Option<&'static str> {
    let same = |word: &str| {
        if exact {
            word == name
        } else {
            word.eq_ignore_ascii_case(name)
        }
    };
    tables
        .iter()
        .flat_map(|table| table.iter())
        .find(|(word, _)| same(word))
        .map(|&(_, code)| code)
}

/// The code of the key an accelerator names in words, in any case.
pub fn accelerator_code(name: &str) -> Option<&'static str> {
    find(&[EDITING, ALIASES, ACCELERATOR_ONLY], name, false)
}

/// The code of the key `sendInputEvent`'s `keyCode` names in words, spelled as Electron does
/// (`Left`, not `left`).
pub fn input_code(name: &str) -> Option<&'static str> {
    find(&[EDITING, ALIASES], name, true)
}

/// The code of the key GPUI names (`"left"`, `"pageup"`). GPUI's names are lower case, so a name
/// with a capital is none of them.
pub fn gpui_code(name: &str) -> Option<&'static str> {
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    find(&[EDITING], name, false)
}

/// A modifier key, by the spellings every part of Electron that names one accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
}

impl Modifier {
    /// The modifier a lower-case word names: `control` or `ctrl`, `meta`, `cmd`, `command` or
    /// `super`, `alt`, `shift`.
    pub fn named(lower: &str) -> Option<Self> {
        Some(match lower {
            "shift" => Self::Shift,
            "control" | "ctrl" => Self::Control,
            "alt" => Self::Alt,
            "meta" | "cmd" | "command" | "super" => Self::Meta,
            _ => return None,
        })
    }

    /// The word a `before-input-event`'s `modifiers` lists it by.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Shift => "shift",
            Self::Control => "control",
            Self::Alt => "alt",
            Self::Meta => "meta",
        }
    }
}

impl crate::Modifiers {
    /// Holds `modifier` too.
    pub fn hold(&mut self, modifier: Modifier) {
        match modifier {
            Modifier::Shift => self.shift = true,
            Modifier::Control => self.ctrl = true,
            Modifier::Alt => self.alt = true,
            Modifier::Meta => self.meta = true,
        }
    }

    /// The modifiers held, in the order `before-input-event` lists them: Shift, Control, Alt, Meta.
    pub fn words(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.shift, Modifier::Shift),
            (self.ctrl, Modifier::Control),
            (self.alt, Modifier::Alt),
            (self.meta, Modifier::Meta),
        ]
        .into_iter()
        .filter_map(|(held, modifier)| held.then_some(modifier.word()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shifted_symbol_is_the_key_that_types_it_and_shift() {
        assert_eq!(typed_by('1'), Some(("Digit1", false)));
        assert_eq!(typed_by('!'), Some(("Digit1", true)));
        assert_eq!(typed_by('a'), Some(("KeyA", false)));
        assert_eq!(typed_by('A'), Some(("KeyA", false)));
        assert_eq!(typed_by('\u{e9}'), None);
        assert_eq!(shifted('1'), '!');
        assert_eq!(shifted('a'), 'A');
        assert_eq!(shifted('\u{e9}'), '\u{e9}');
        for &(plain, shift, code) in PAIRS {
            assert_eq!(shifted(plain), shift);
            assert_eq!((code_of(plain), code_of(shift)), (code, code));
        }
    }

    #[test]
    fn the_words_of_a_key_are_read_by_the_entry_that_may_read_them() {
        assert_eq!(accelerator_code("esc"), Some("Escape"));
        assert_eq!(accelerator_code("VOLUMEUP"), Some("AudioVolumeUp"));
        assert_eq!(input_code("Esc"), Some("Escape"));
        assert_eq!(input_code("esc"), None);
        assert_eq!(input_code("VolumeUp"), None);
        assert_eq!(gpui_code("pageup"), Some("PageUp"));
        assert_eq!(gpui_code("return"), None);
        assert_eq!(gpui_code("Enter"), None);
        assert_eq!(gpui_code("PageUp"), None);
        assert_eq!(function_code(24), Some("F24"));
        assert_eq!(function_code(25), None);
        assert_eq!(function_code(0), None);
    }
}
