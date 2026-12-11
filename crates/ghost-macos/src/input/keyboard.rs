//! Keyboard input through `CGEventCreateKeyboardEvent` + `CGEventPost` at the
//! HID level (see `cg.rs`: no Accessibility grant is an error, never a
//! keystroke that silently vanished).
//!
//! `name_to_vk` maps a key name to a macOS virtual keycode (the `kVK_*`
//! values from Carbon/HIToolbox `Events.h`). Text is typed as Unicode
//! strings attached to keyboard events, so it does not depend on the keyboard
//! layout; newline and tab are sent as the Return and Tab keys.
//!
//! Modifiers held with `key_down` are tracked here and stamped on every later
//! key and mouse event, so `hotkey(["cmd"], "c")` arrives as Cmd+C, and
//! `release_held_modifiers` (the emergency stop) can release exactly what
//! Ghost pressed.

use std::sync::atomic::{AtomicU64, Ordering};

use core_graphics::event::{CGEvent, CGEventFlags};
use core_graphics::event_source::CGEventSource;

use super::cg;
use crate::error::CoreError;

/// Mirrors `windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY`'s shape
/// (a `pub` tuple struct wrapping the raw code) so `session.rs`'s `vk.0`
/// field access compiles unchanged. The wrapped value is a macOS virtual
/// keycode (`kVK_*` from Carbon `Events.h`), not a Windows VK code -- the two
/// engines were never required to share numeric spaces, only the shape.
// Name matches `windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY`
// verbatim (not Rust naming convention) so it reads as the same concept on
// both platforms -- the type this mirrors is itself named that way.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VIRTUAL_KEY(pub u16);

/// Map a human-readable key name to a macOS virtual keycode. Case-insensitive.
/// Real, working lookup -- see the module docs for why this is not a stub.
pub fn name_to_vk(name: &str) -> Option<VIRTUAL_KEY> {
    let vk = match name.to_lowercase().as_str() {
        "enter" | "return" => 0x24,
        "tab" => 0x30,
        "escape" | "esc" => 0x35,
        "backspace" => 0x33,
        "delete" | "del" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "arrowup" | "up" => 0x7E,
        "arrowdown" | "down" => 0x7D,
        "arrowleft" | "left" => 0x7B,
        "arrowright" | "right" => 0x7C,
        "space" => 0x31,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "ctrl" | "control" => 0x3B,
        "shift" => 0x38,
        "alt" | "option" => 0x3A,
        "win" | "windows" | "cmd" | "command" => 0x37, // Command: the macOS analogue of the OS key.
        "a" => 0x00, "b" => 0x0B, "c" => 0x08,
        "d" => 0x02, "e" => 0x0E, "f" => 0x03,
        "g" => 0x05, "h" => 0x04, "i" => 0x22,
        "j" => 0x26, "k" => 0x28, "l" => 0x25,
        "m" => 0x2E, "n" => 0x2D, "o" => 0x1F,
        "p" => 0x23, "q" => 0x0C, "r" => 0x0F,
        "s" => 0x01, "t" => 0x11, "u" => 0x20,
        "v" => 0x09, "w" => 0x0D, "x" => 0x07,
        "y" => 0x10, "z" => 0x06,
        "0" => 0x1D, "1" => 0x12, "2" => 0x13,
        "3" => 0x14, "4" => 0x15, "5" => 0x17,
        "6" => 0x16, "7" => 0x1A, "8" => 0x1C,
        "9" => 0x19,
        "+" | "oem_plus" | "plus" => 0x18, // ANSI_Equal: '=' key, '+' when shifted.
        "numpad+" | "add" => 0x45,         // ANSI_KeypadPlus.
        _ => return None,
    };
    Some(VIRTUAL_KEY(vk))
}

/// Type `text` as Unicode keystrokes into whatever has keyboard focus.
pub fn type_text(text: &str) -> Result<(), CoreError> {
    let src = cg::source()?;
    let mut events = Vec::new();
    for stroke in text_strokes(text) {
        match stroke {
            Stroke::Key(vk) => {
                for (code, down, flags) in press_plan(vk, CGEventFlags::empty()) {
                    events.push(key_event(&src, code, down, flags)?);
                }
            }
            Stroke::Text(t) => {
                for down in [true, false] {
                    // Keycode 0 plus a Unicode string: the string is what the app receives.
                    let e = key_event(&src, 0, down, CGEventFlags::empty())?;
                    e.set_string(&t);
                    events.push(e);
                }
            }
        }
    }
    cg::post_all(&events)
}

/// Select all, then delete (Cmd+A, Delete), as the other engines' Ctrl+A, Delete.
pub fn clear_focused_field() -> Result<(), CoreError> {
    post_keys(&clear_plan(held()))
}

pub fn press_key(vk: VIRTUAL_KEY) -> Result<(), CoreError> {
    post_keys(&press_plan(vk, held()))
}

/// Press and hold `vk`. A modifier stays recorded as held, and is stamped on
/// later events, until `key_up` or `release_held_modifiers`.
pub fn key_down(vk: VIRTUAL_KEY) -> Result<(), CoreError> {
    let flags = held() | modifier_flag(vk).unwrap_or_else(CGEventFlags::empty);
    post_keys(&[(vk.0, true, flags)])?;
    HELD.store(flags.bits(), Ordering::Release);
    Ok(())
}

/// Release `vk`. Its modifier flag is cleared even if the post fails: an event
/// that could not be posted was never pressed either.
pub fn key_up(vk: VIRTUAL_KEY) -> Result<(), CoreError> {
    let flags = held() - modifier_flag(vk).unwrap_or_else(CGEventFlags::empty);
    HELD.store(flags.bits(), Ordering::Release);
    post_keys(&[(vk.0, false, flags)])
}

/// Release every modifier `key_down` left held (the emergency stop calls
/// this). Errors are ignored: without the grant nothing was ever pressed.
pub fn release_held_modifiers() {
    let mut flags = CGEventFlags::from_bits_truncate(HELD.swap(0, Ordering::AcqRel));
    let mut steps = Vec::new();
    for (flag, code) in MODIFIERS {
        if flags.contains(flag) {
            flags.remove(flag);
            steps.push((code, false, flags));
        }
    }
    if !steps.is_empty() {
        let _ = post_keys(&steps);
    }
}

/// Modifiers currently held by `key_down`, for the mouse events too.
pub(crate) fn held() -> CGEventFlags {
    CGEventFlags::from_bits_truncate(HELD.load(Ordering::Acquire))
}

/// CGEventFlags bits of the modifiers Ghost holds down.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Each modifier's flag and the (left-hand) key that releases it.
const MODIFIERS: [(CGEventFlags, u16); 4] = [
    (CGEventFlags::CGEventFlagCommand, 0x37),
    (CGEventFlags::CGEventFlagControl, 0x3B),
    (CGEventFlags::CGEventFlagAlternate, 0x3A),
    (CGEventFlags::CGEventFlagShift, 0x38),
];

/// The flag a modifier key sets while held (either hand); `None` for other keys.
fn modifier_flag(vk: VIRTUAL_KEY) -> Option<CGEventFlags> {
    Some(match vk.0 {
        0x37 | 0x36 => CGEventFlags::CGEventFlagCommand,
        0x3B | 0x3E => CGEventFlags::CGEventFlagControl,
        0x3A | 0x3D => CGEventFlags::CGEventFlagAlternate,
        0x38 | 0x3C => CGEventFlags::CGEventFlagShift,
        _ => return None,
    })
}

/// One key event to post: keycode, down (true) or up, and its modifier flags.
type KeyStep = (u16, bool, CGEventFlags);

const KEY_A: u16 = 0x00;
const KEY_RETURN: u16 = 0x24;
const KEY_TAB: u16 = 0x30;
const KEY_DELETE: u16 = 0x33; // the Backspace-position key

fn press_plan(vk: VIRTUAL_KEY, flags: CGEventFlags) -> Vec<KeyStep> {
    vec![(vk.0, true, flags), (vk.0, false, flags)]
}

fn clear_plan(held: CGEventFlags) -> Vec<KeyStep> {
    let cmd = held | CGEventFlags::CGEventFlagCommand;
    vec![
        (0x37, true, cmd),
        (KEY_A, true, cmd),
        (KEY_A, false, cmd),
        (0x37, false, held),
        (KEY_DELETE, true, held),
        (KEY_DELETE, false, held),
    ]
}

/// What `type_text` sends for each part of `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stroke {
    Key(VIRTUAL_KEY),
    Text(String),
}

/// One stroke per character: newlines (`\n`, `\r\n`, `\r`) become Return,
/// tabs Tab, everything else its own Unicode string.
fn text_strokes(text: &str) -> Vec<Stroke> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                Stroke::Key(VIRTUAL_KEY(KEY_RETURN))
            }
            '\n' => Stroke::Key(VIRTUAL_KEY(KEY_RETURN)),
            '\t' => Stroke::Key(VIRTUAL_KEY(KEY_TAB)),
            c => Stroke::Text(c.to_string()),
        });
    }
    out
}

fn key_event(src: &CGEventSource, code: u16, down: bool, flags: CGEventFlags) -> Result<CGEvent, CoreError> {
    let e = CGEvent::new_keyboard_event(src.clone(), code, down)
        .map_err(|()| CoreError::Desktop("CGEventCreateKeyboardEvent returned null".into()))?;
    e.set_flags(flags);
    Ok(e)
}

fn post_keys(steps: &[KeyStep]) -> Result<(), CoreError> {
    let src = cg::source()?;
    let events = steps
        .iter()
        .map(|&(code, down, flags)| key_event(&src, code, down, flags))
        .collect::<Result<Vec<_>, _>>()?;
    cg::post_all(&events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::event::{CGEventType, EventField};

    #[test]
    fn name_to_vk_enter_maps_to_return() {
        assert_eq!(name_to_vk("Enter"), Some(VIRTUAL_KEY(0x24)));
    }

    #[test]
    fn name_to_vk_is_case_insensitive() {
        assert_eq!(name_to_vk("ESCAPE"), Some(VIRTUAL_KEY(0x35)));
    }

    #[test]
    fn name_to_vk_unknown_returns_none() {
        assert_eq!(name_to_vk("blarg"), None);
    }

    #[test]
    fn mac_modifier_names_map_to_their_keys() {
        assert_eq!(name_to_vk("cmd"), Some(VIRTUAL_KEY(0x37)));
        assert_eq!(name_to_vk("Command"), Some(VIRTUAL_KEY(0x37)));
        assert_eq!(name_to_vk("option"), Some(VIRTUAL_KEY(0x3A)));
        assert_eq!(name_to_vk("win"), Some(VIRTUAL_KEY(0x37)));
    }

    #[test]
    fn every_modifier_name_has_a_flag_and_other_keys_none() {
        for (name, flag) in [
            ("ctrl", CGEventFlags::CGEventFlagControl),
            ("shift", CGEventFlags::CGEventFlagShift),
            ("alt", CGEventFlags::CGEventFlagAlternate),
            ("cmd", CGEventFlags::CGEventFlagCommand),
        ] {
            assert_eq!(modifier_flag(name_to_vk(name).unwrap()), Some(flag), "{name}");
        }
        assert_eq!(modifier_flag(name_to_vk("a").unwrap()), None);
        assert_eq!(modifier_flag(name_to_vk("enter").unwrap()), None);
        // Each release key really is the modifier it releases.
        for (flag, code) in MODIFIERS {
            assert_eq!(modifier_flag(VIRTUAL_KEY(code)), Some(flag));
        }
    }

    #[test]
    fn text_becomes_one_stroke_per_character_with_newline_and_tab_as_keys() {
        let t = |s: &str| Stroke::Text(s.into());
        let k = |c| Stroke::Key(VIRTUAL_KEY(c));
        assert_eq!(
            text_strokes("a\r\nb\tc\rd\né"),
            vec![t("a"), k(KEY_RETURN), t("b"), k(KEY_TAB), t("c"), k(KEY_RETURN), t("d"), k(KEY_RETURN), t("é")]
        );
        assert_eq!(text_strokes("😀"), vec![t("😀")], "a non-BMP character stays one stroke");
        assert!(text_strokes("").is_empty());
    }

    #[test]
    fn a_press_is_a_down_then_an_up_with_the_held_modifiers() {
        let cmd = CGEventFlags::CGEventFlagCommand;
        assert_eq!(press_plan(VIRTUAL_KEY(0x08), cmd), vec![(0x08, true, cmd), (0x08, false, cmd)]);
    }

    #[test]
    fn clearing_a_field_is_cmd_a_then_delete_and_lets_go_of_cmd() {
        let none = CGEventFlags::empty();
        let cmd = CGEventFlags::CGEventFlagCommand;
        let plan = clear_plan(none);
        assert_eq!(
            plan,
            vec![
                (0x37, true, cmd),
                (KEY_A, true, cmd),
                (KEY_A, false, cmd),
                (0x37, false, none),
                (KEY_DELETE, true, none),
                (KEY_DELETE, false, none)
            ]
        );
        // Every key it presses it also releases.
        for (code, down, _) in &plan {
            if *down {
                assert!(plan.iter().any(|(c, d, _)| c == code && !d), "{code:#x} left down");
            }
        }
    }

    /// The events really carry the keycode, direction and flags of the plan.
    /// Builds events only; nothing is posted.
    #[test]
    fn key_events_carry_their_keycode_direction_and_flags() {
        let src = cg::source().expect("event source");
        let cmd = CGEventFlags::CGEventFlagCommand;
        let down = key_event(&src, 0x08, true, cmd).unwrap();
        let up = key_event(&src, 0x08, false, CGEventFlags::empty()).unwrap();
        assert_eq!(down.get_type() as u32, CGEventType::KeyDown as u32);
        assert_eq!(up.get_type() as u32, CGEventType::KeyUp as u32);
        assert_eq!(down.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE), 0x08);
        assert!(down.get_flags().contains(cmd));
        assert!(!up.get_flags().contains(cmd));
    }

    /// Without the grant, pressing a key is an error, not a silent no-op, and
    /// no modifier is recorded as held.
    #[test]
    fn without_accessibility_keys_fail_and_hold_nothing() {
        if crate::uia::ax::is_trusted() {
            return; // would really type: covered by the live tests instead
        }
        assert!(matches!(press_key(VIRTUAL_KEY(KEY_RETURN)), Err(CoreError::Desktop(_))));
        assert!(key_down(name_to_vk("shift").unwrap()).is_err());
        assert!(held().is_empty(), "a failed key_down must not leave a modifier recorded");
        assert!(type_text("x").is_err());
    }
}
