//! GPUI's keys as the page's `KeyboardEvent` has them.
//!
//! GPUI names a key by its logical name (`"enter"`, `"left"`, `"a"`) and says the text it makes
//! (`key_char`); the page wants `key` (what it types or is called) and `code` (which key on the
//! keyboard). GPUI has no scan code, so `code` is inferred for a US layout: another layout gets
//! the code of the key that makes the same character on a US keyboard, which is not what
//! Chromium reports (a known deviation, recorded in P32's 「状态」).
//!
//! The pairs below are what Electron 39.8.10 reports for the same keys (observed with
//! `webContents.sendInputEvent` on a hidden window).

use gpui::Keystroke;
use verve_dom::{Key, Modifiers, keys};

/// The modifiers a page sees for the ones GPUI says are held. The Windows key (`platform` on
/// Windows) is `meta`, as it is for Chromium.
pub fn modifiers(held: &gpui::Modifiers) -> Modifiers {
    Modifiers {
        ctrl: held.control,
        shift: held.shift,
        alt: held.alt,
        meta: held.platform,
    }
}

/// The key a page hears for `keystroke`, `held` if the system is repeating it. `None` for a key
/// that means nothing to a page (GPUI's own names for a lone modifier).
pub fn key_of(keystroke: &Keystroke, held: bool) -> Option<Key> {
    key_with(keystroke, held, &keystroke.modifiers)
}

/// [`key_of`] with the modifiers `held_now` as the shell tracks them. GPUI's Windows backend
/// clears `shift` from the keystroke when the key is turned into its shifted character (`!`, `:`,
/// `+`), so the page would never hear Shift on those keys: the modifiers come from the window.
pub fn key_with(keystroke: &Keystroke, held: bool, held_now: &gpui::Modifiers) -> Option<Key> {
    let shift = held_now.shift;
    let (key, code) = named(&keystroke.key).or_else(|| typed(keystroke, shift))?;
    Some(Key {
        key,
        code,
        modifiers: modifiers(held_now),
        repeat: held,
    })
}

/// `key` as a dead key (an accent that waits for the letter it goes on): Chromium's `key` for it
/// is `Dead`, on the code of the key that was pressed.
pub fn dead(key: Key) -> Key {
    Key {
        key: "Dead".to_owned(),
        ..key
    }
}

/// The `key` and `code` of a key GPUI names rather than types.
fn named(name: &str) -> Option<(String, String)> {
    let both = |key: &str, code: &str| Some((key.to_owned(), code.to_owned()));
    if let Some(code) = keys::gpui_code(name) {
        return both(if code == "Space" { " " } else { code }, code);
    }
    match name {
        "menu" => both("ContextMenu", "ContextMenu"),
        "back" => both("BrowserBack", "BrowserBack"),
        "forward" => both("BrowserForward", "BrowserForward"),
        _ => {
            let number = name.strip_prefix('f')?.parse::<u8>().ok()?;
            let function = keys::function_code(usize::from(number))?;
            both(function, function)
        }
    }
}

/// The `key` and `code` of a key that types a character: the text it made if GPUI says one,
/// else the character with Shift applied to it.
fn typed(keystroke: &Keystroke, shift: bool) -> Option<(String, String)> {
    let mut chars = keystroke.key.chars();
    let base = chars.next().filter(|_| chars.next().is_none())?;
    let key = match keystroke.key_char.as_deref() {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ if shift => keys::shifted(base).to_string(),
        _ => base.to_string(),
    };
    Some((key, keys::code_of(base).to_owned()))
}

/// The modifier keys that went down or came up between two states, as `(down, key)` in the
/// order Control, Shift, Alt, Meta. A key's own event carries the modifiers as they are after it,
/// so the `keydown` of Shift has `shiftKey` and its `keyup` does not.
pub fn modifier_changes(before: &gpui::Modifiers, after: &gpui::Modifiers) -> Vec<(bool, Key)> {
    let held = modifiers(after);
    let keys = [
        (before.control, after.control, "Control", "ControlLeft"),
        (before.shift, after.shift, "Shift", "ShiftLeft"),
        (before.alt, after.alt, "Alt", "AltLeft"),
        (before.platform, after.platform, "Meta", "MetaLeft"),
    ];
    keys.into_iter()
        .filter(|(was, is, ..)| was != is)
        .map(|(_, is, key, code)| {
            let key = Key {
                key: key.to_owned(),
                code: code.to_owned(),
                modifiers: held,
                repeat: false,
            };
            (is, key)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(key: &str, key_char: Option<&str>, mods: gpui::Modifiers) -> Keystroke {
        Keystroke {
            modifiers: mods,
            key: key.to_owned(),
            key_char: key_char.map(str::to_owned),
        }
    }

    #[test]
    fn modifiers_and_modifier_changes_follow_chromium_order_and_post_state() {
        let none = gpui::Modifiers::default();
        let all = gpui::Modifiers {
            control: true,
            shift: true,
            alt: true,
            platform: true,
            function: false,
        };
        assert_eq!(
            modifiers(&all),
            Modifiers {
                ctrl: true,
                shift: true,
                alt: true,
                meta: true,
            }
        );

        let pressed = modifier_changes(&none, &all);
        let labels: Vec<(bool, &str, &str)> = pressed
            .iter()
            .map(|(down, k)| (*down, k.key.as_str(), k.code.as_str()))
            .collect();
        assert_eq!(
            labels,
            vec![
                (true, "Control", "ControlLeft"),
                (true, "Shift", "ShiftLeft"),
                (true, "Alt", "AltLeft"),
                (true, "Meta", "MetaLeft"),
            ]
        );
        assert!(
            pressed
                .iter()
                .all(|(_, k)| k.modifiers.ctrl && k.modifiers.meta)
        );

        // Releasing Shift reports down=false with shift=false in the post-state.
        let mut without_shift = all;
        without_shift.shift = false;
        let released = modifier_changes(&all, &without_shift);
        assert_eq!(released.len(), 1);
        assert!(!released[0].0);
        assert_eq!(released[0].1.key, "Shift");
        assert!(!released[0].1.modifiers.shift);
        assert!(released[0].1.modifiers.ctrl);

        assert!(modifier_changes(&all, &all).is_empty());
    }

    #[test]
    fn named_keys_and_function_keys_map_to_dom_key_and_code() {
        let none = gpui::Modifiers::default();

        let space = key_of(&ks("space", Some(" "), none), false).expect("space");
        assert_eq!((space.key.as_str(), space.code.as_str()), (" ", "Space"));

        let enter = key_of(&ks("enter", None, none), true).expect("enter");
        assert_eq!(
            (enter.key.as_str(), enter.code.as_str()),
            ("Enter", "Enter")
        );
        assert!(enter.repeat);

        let menu = key_of(&ks("menu", None, none), false).expect("menu");
        assert_eq!(
            (menu.key.as_str(), menu.code.as_str()),
            ("ContextMenu", "ContextMenu")
        );

        let back = key_of(&ks("back", None, none), false).expect("back");
        assert_eq!(
            (back.key.as_str(), back.code.as_str()),
            ("BrowserBack", "BrowserBack")
        );
        let fwd = key_of(&ks("forward", None, none), false).expect("forward");
        assert_eq!(
            (fwd.key.as_str(), fwd.code.as_str()),
            ("BrowserForward", "BrowserForward")
        );

        let f12 = key_of(&ks("f12", None, none), false).expect("f12");
        assert_eq!((f12.key.as_str(), f12.code.as_str()), ("F12", "F12"));
        assert!(key_of(&ks("f99", None, none), false).is_none());
        assert!(key_of(&ks("unknown-modifier", None, none), false).is_none());
    }

    #[test]
    fn typed_keys_honor_key_char_and_recover_shift_from_window_modifiers() {
        let none = gpui::Modifiers::default();
        let shift = gpui::Modifiers {
            shift: true,
            ..gpui::Modifiers::default()
        };

        // Windows GPUI clears shift on the keystroke while passing shifted `key_char`.
        let bang = key_with(&ks("1", Some("!"), none), false, &shift).expect("bang");
        assert_eq!(bang.key, "!");
        assert_eq!(bang.code, "Digit1");
        assert!(bang.modifiers.shift);

        // When `key_char` is absent or empty, `shift` in `held_now` shifts the base character.
        let upper_a = key_with(&ks("a", None, none), false, &shift).expect("A");
        assert_eq!(upper_a.key, "A");
        assert_eq!(upper_a.code, "KeyA");
        assert!(upper_a.modifiers.shift);

        let lower_a = key_with(&ks("a", Some(""), none), false, &none).expect("a");
        assert_eq!(lower_a.key, "a");
        assert_eq!(lower_a.code, "KeyA");
        assert!(!lower_a.modifiers.shift);
    }

    #[test]
    fn dead_key_replaces_key_label_while_preserving_code_and_modifiers() {
        let alt = gpui::Modifiers {
            alt: true,
            ..gpui::Modifiers::default()
        };
        let base = key_of(&ks("e", Some("´"), alt), false).expect("base");
        let accented = dead(base.clone());
        assert_eq!(accented.key, "Dead");
        assert_eq!(accented.code, base.code);
        assert_eq!(accented.modifiers, base.modifiers);
        assert_eq!(accented.repeat, base.repeat);
    }
}
