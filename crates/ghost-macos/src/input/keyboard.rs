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

/// How long the select-all keys get before Delete. Chrome routes Select All, a
/// menu command, through its browser process, so a Delete posted straight
/// behind it can reach the page first and leave all but the last character (4
/// of 120 runs). Measured on Chrome 145: 40 ms cleared 120 of 120.
const SELECT_ALL_SETTLE: std::time::Duration = std::time::Duration::from_millis(40);

/// Clear the focused text field.
///
/// `Cmd+A` is an Edit > Select All menu key equivalent. An app with no such
/// menu (the bundled InvoiceApp, some Electron apps, custom-drawn views)
/// ignores it, and the Delete that follows only backspaces one character.
///
/// The Accessibility tree is tried first, because it does not depend on that
/// menu:
/// - a settable `AXValue` on a non-secure text role (native fields and web
///   inputs exposed as `AXTextField`) is replaced with `""`;
/// - a web text area is never written: it may be a contenteditable element,
///   which gets no `input` event from an AX write, so the page would keep the
///   old text in its own state while the field reads empty;
/// - a secure field is never written through `AXValue` (that attribute is
///   bullets while the field holds text, or `""` when it is empty, and it is
///   not a value we may set);
/// - a non-text role such as `AXWebArea` is never written (that can blank the
///   page);
/// - when the value is not settable but the selection is, the whole range is
///   selected and `AXSelectedText` is set to `""`.
///
/// Anything AX cannot confirm falls through to [`clear_plan`]: Cmd+A for
/// editors that handle that key themselves, then the text-system bindings
/// (Cmd+Up/Left, Shift+Cmd+Down/Right) which NSTextField, NSTextView,
/// NSSecureTextField and web inputs honor without a menu, then, after
/// [`SELECT_ALL_SETTLE`], Delete.
pub fn clear_focused_field() -> Result<(), CoreError> {
    if clear_focused_via_ax() {
        return Ok(());
    }
    let plan = clear_plan(held());
    let (select_all, delete) = split_before_delete(&plan);
    post_keys(select_all)?;
    std::thread::sleep(SELECT_ALL_SETTLE);
    post_keys(delete)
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
/// Left Command. Named for the clear-plan tests; the plan itself presses the
/// key from [`MODIFIERS`].
#[cfg(test)]
const KEY_COMMAND: u16 = 0x37;
const KEY_LEFT: u16 = 0x7B;
const KEY_RIGHT: u16 = 0x7C;
const KEY_DOWN: u16 = 0x7D;
const KEY_UP: u16 = 0x7E;

fn press_plan(vk: VIRTUAL_KEY, flags: CGEventFlags) -> Vec<KeyStep> {
    vec![(vk.0, true, flags), (vk.0, false, flags)]
}

/// How to clear the focused element once its AX facts are known. Pure: the
/// keystroke plan and the AX calls live with the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusedClear {
    /// The field is already empty. Do not type.
    AlreadyEmpty,
    /// Replace `AXValue` with "". Never chosen for a secure field.
    SetValue,
    /// Select `[0, chars)` and replace `AXSelectedText` with "".
    /// `chars` is a UTF-16 length, which is what AX ranges count.
    SelectAll { chars: i64 },
    /// AX cannot clear this element. Post [`clear_plan`].
    Keystrokes,
}

/// Facts read off `AXFocusedUIElement`. For a secure field `value` is the
/// `AXValue` macOS returns (bullets, or `""` when empty), never the password.
struct FocusedText<'a> {
    role: &'a str,
    subrole: Option<&'a str>,
    value_settable: bool,
    selected_text_settable: bool,
    value: Option<&'a str>,
    char_count: Option<i64>,
    web_text_area: bool,
}

fn is_secure_text(role: &str, subrole: Option<&str>) -> bool {
    role == "AXSecureTextField" || subrole == Some("AXSecureTextField")
}

fn is_text_entry(role: &str, subrole: Option<&str>) -> bool {
    is_secure_text(role, subrole)
        || matches!(role, "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox")
}

/// UTF-16 units in `value`. AX text ranges count those, not Unicode scalars,
/// so a single emoji is a range of length 2.
fn ax_range_len(value: &str) -> i64 {
    i64::try_from(value.encode_utf16().count()).unwrap_or(i64::MAX)
}

fn focused_clear_plan(f: &FocusedText<'_>) -> FocusedClear {
    if !is_text_entry(f.role, f.subrole) {
        // A web area's AXValue is the page, not the focused field.
        return FocusedClear::Keystrokes;
    }
    let secure = is_secure_text(f.role, f.subrole);
    // A plain field that reads "" is empty even when it also reports a count:
    // the string is the text. A secure field is not: bullets are a holding
    // field, and a non-zero AXNumberOfCharacters overrides an empty string.
    if !secure && f.value == Some("") {
        return FocusedClear::AlreadyEmpty;
    }
    if secure && clear_confirmed(f.char_count, f.value) {
        return FocusedClear::AlreadyEmpty;
    }
    // A reported length of 0 is empty, unless a readable value contradicts it.
    if f.char_count == Some(0) && f.value.unwrap_or("").is_empty() {
        return FocusedClear::AlreadyEmpty;
    }
    if f.web_text_area {
        // Only real keys tell a contenteditable's page that its text is gone.
        return FocusedClear::Keystrokes;
    }
    if !secure && f.value_settable {
        return FocusedClear::SetValue;
    }
    if f.selected_text_settable {
        let from_value = if secure { None } else { f.value.map(ax_range_len) };
        if let Some(n) = f.char_count.or(from_value).filter(|n| *n > 0) {
            return FocusedClear::SelectAll { chars: n };
        }
    }
    FocusedClear::Keystrokes
}

/// True when a write we already issued is visibly empty.
///
/// `AXNumberOfCharacters` wins when the field reports it: 0 is empty unless a
/// non-empty value contradicts it, and any other count is not empty. With no
/// count, `AXValue == ""` is empty. That includes an `NSSecureTextField`: a
/// holding one reads as bullets, so `""` is not a hidden password. A missing
/// value with no count is not proof, and the keystroke fallback still runs.
fn clear_confirmed(char_count: Option<i64>, value: Option<&str>) -> bool {
    match crate::uia::element::ax_reported_len(char_count, value) {
        Some(0) => value.unwrap_or("").is_empty(),
        _ => false,
    }
}

fn clear_focused_via_ax() -> bool {
    let Ok(Some(el)) = crate::uia::ax::focused_ui_element() else {
        return false;
    };
    let role = el.string_attr("AXRole").unwrap_or_default();
    let subrole = el.string_attr("AXSubrole");
    // Secure fields included: AXValue is bullets or "", not the password, and
    // "" is what an empty NSSecureTextField reports when it has no count.
    let value = el.string_attr("AXValue");
    let char_count = el.string_attr("AXNumberOfCharacters").and_then(|s| s.parse().ok());
    let facts = FocusedText {
        role: role.as_str(),
        subrole: subrole.as_deref(),
        value_settable: el.is_settable("AXValue"),
        selected_text_settable: el.is_settable("AXSelectedText"),
        value: value.as_deref(),
        char_count,
        web_text_area: el.is_web_text_area(),
    };
    match focused_clear_plan(&facts) {
        FocusedClear::AlreadyEmpty => true,
        FocusedClear::SetValue => {
            el.set_string("AXValue", "").is_ok()
                && clear_confirmed(read_char_count(&el), el.string_attr("AXValue").as_deref())
        }
        FocusedClear::SelectAll { chars } => {
            if el.set_cf_range("AXSelectedTextRange", 0, chars).is_err() {
                return false;
            }
            if el.set_string("AXSelectedText", "").is_err() {
                return false;
            }
            clear_confirmed(read_char_count(&el), el.string_attr("AXValue").as_deref())
        }
        FocusedClear::Keystrokes => false,
    }
}

fn read_char_count(el: &crate::uia::ax::Ax) -> Option<i64> {
    el.string_attr("AXNumberOfCharacters").and_then(|s| s.parse().ok())
}

/// Press `keys` as one chord of `held | extra`, then release only the
/// modifiers this chord pressed. A modifier the caller already holds stays
/// held: releasing it would unstick a key `key_down` still owns.
fn tap_chord(out: &mut Vec<KeyStep>, held: CGEventFlags, extra: CGEventFlags, keys: &[u16]) {
    let flags = held | extra;
    let mut pressed = Vec::new();
    for (flag, code) in MODIFIERS {
        if extra.contains(flag) && !held.contains(flag) {
            out.push((code, true, flags));
            pressed.push(code);
        }
    }
    for &key in keys {
        out.push((key, true, flags));
        out.push((key, false, flags));
    }
    for code in pressed.into_iter().rev() {
        out.push((code, false, held));
    }
}

/// Cmd+A, then a menu-independent select-all, then Delete.
///
/// Cmd+A covers editors that handle that key themselves (Chromium, Monaco)
/// and apps whose Edit menu has Select All. The following Cmd+Up, Cmd+Left,
/// Shift+Cmd+Down, Shift+Cmd+Right is `DefaultKeyBinding.dict` (start of the
/// document and the line, then select to the end of both), which is what
/// actually selects in an NSTextField when the app has no Edit menu.
fn clear_plan(held: CGEventFlags) -> Vec<KeyStep> {
    let mut steps = Vec::new();
    let cmd = CGEventFlags::CGEventFlagCommand;
    let select = CGEventFlags::CGEventFlagCommand | CGEventFlags::CGEventFlagShift;
    tap_chord(&mut steps, held, cmd, &[KEY_A, KEY_UP, KEY_LEFT]);
    tap_chord(&mut steps, held, select, &[KEY_DOWN, KEY_RIGHT]);
    tap_chord(&mut steps, held, CGEventFlags::empty(), &[KEY_DELETE]);
    steps
}

/// [`clear_plan`] cut where the pause goes: the select-all keys, then Delete
/// down and up, its last two steps.
fn split_before_delete(plan: &[KeyStep]) -> (&[KeyStep], &[KeyStep]) {
    plan.split_at(plan.len() - 2)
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
    fn clearing_a_field_posts_the_selection_and_delete_apart() {
        // The pause goes between the two, with every modifier already let go of:
        // Delete down and up are the last two steps, and nothing before them is Delete.
        let plan = clear_plan(CGEventFlags::empty());
        let (select_all, delete) = split_before_delete(&plan);
        assert_eq!(delete.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(KEY_DELETE, true), (KEY_DELETE, false)]);
        assert!(select_all.iter().all(|s| s.0 != KEY_DELETE));
        assert!(select_all.last().unwrap().2.is_empty(), "no modifier is left down across the pause");
    }

    #[test]
    fn clearing_a_field_selects_without_an_edit_menu_then_deletes() {
        let none = CGEventFlags::empty();
        let cmd = CGEventFlags::CGEventFlagCommand;
        let shift = CGEventFlags::CGEventFlagShift;
        let shift_cmd = cmd | shift;
        const KEY_SHIFT: u16 = 0x38;
        // Cmd+A is necessary but not sufficient: it is a menu key equivalent,
        // so InvoiceApp (no main menu) ignores it and Delete removes one
        // character. Cmd+Up/Left then Shift+Cmd+Down/Right is the text-system
        // select-all, which does not go through the menu.
        let plan = clear_plan(none);
        assert_eq!(
            plan,
            vec![
                (KEY_COMMAND, true, cmd),
                (KEY_A, true, cmd),
                (KEY_A, false, cmd),
                (KEY_UP, true, cmd),
                (KEY_UP, false, cmd),
                (KEY_LEFT, true, cmd),
                (KEY_LEFT, false, cmd),
                (KEY_COMMAND, false, none),
                (KEY_COMMAND, true, shift_cmd),
                (KEY_SHIFT, true, shift_cmd),
                (KEY_DOWN, true, shift_cmd),
                (KEY_DOWN, false, shift_cmd),
                (KEY_RIGHT, true, shift_cmd),
                (KEY_RIGHT, false, shift_cmd),
                (KEY_SHIFT, false, none),
                (KEY_COMMAND, false, none),
                (KEY_DELETE, true, none),
                (KEY_DELETE, false, none),
            ]
        );
        let delete_at = plan.iter().position(|(c, _, _)| *c == KEY_DELETE).unwrap();
        assert!(plan[..delete_at].iter().any(|(c, _, f)| *c == KEY_A && f.contains(cmd)));
        assert!(plan[..delete_at].iter().any(|(c, _, f)| *c == KEY_UP && f.contains(cmd) && !f.contains(shift)));
        assert!(plan[..delete_at].iter().any(|(c, _, f)| *c == KEY_DOWN && f.contains(shift_cmd)));
        // Every key it presses it also releases, and Delete is not a modified key.
        for (code, down, _) in &plan {
            if *down {
                assert!(plan.iter().any(|(c, d, _)| c == code && !d), "{code:#x} left down");
            }
        }
        assert!(!plan.last().unwrap().2.contains(cmd));
    }

    #[test]
    fn clearing_does_not_release_a_modifier_the_caller_already_holds() {
        let shift = CGEventFlags::CGEventFlagShift;
        let plan = clear_plan(shift);
        assert!(!plan.iter().any(|(c, _, _)| *c == 0x38), "Shift was already held");
        assert!(plan.last().unwrap().2.contains(shift), "Delete keeps the caller's Shift");
        let cmd = CGEventFlags::CGEventFlagCommand;
        let plan = clear_plan(cmd);
        assert!(
            !plan.iter().any(|(c, down, _)| *c == KEY_COMMAND && !down),
            "Command was already held, so the plan must not release it"
        );
        assert!(plan.iter().any(|(c, _, f)| *c == KEY_A && f.contains(cmd)));
    }

    fn facts<'a>(
        role: &'a str,
        subrole: Option<&'a str>,
        value_settable: bool,
        selected_text_settable: bool,
        value: Option<&'a str>,
        char_count: Option<i64>,
    ) -> FocusedText<'a> {
        FocusedText { role, subrole, value_settable, selected_text_settable, value, char_count, web_text_area: false }
    }

    #[test]
    fn ax_clear_writes_native_and_web_text_fields_and_not_secure_or_pages() {
        // Native NSTextField and NSTextView, and a web <input>.
        assert_eq!(
            focused_clear_plan(&facts("AXTextField", None, true, true, Some("INV-1"), Some(5))),
            FocusedClear::SetValue
        );
        assert_eq!(
            focused_clear_plan(&facts("AXTextArea", None, true, false, Some("hello"), None)),
            FocusedClear::SetValue
        );
        assert_eq!(
            focused_clear_plan(&facts("AXSearchField", None, true, false, Some("q"), Some(1))),
            FocusedClear::SetValue
        );
        // Already empty: no keystrokes, no write.
        assert_eq!(
            focused_clear_plan(&facts("AXTextField", None, true, true, Some(""), Some(0))),
            FocusedClear::AlreadyEmpty
        );
        // Secure: never AXValue. Bullets mean it still holds text; "" with no
        // count is empty (NSSecureTextField). A non-zero count still wins.
        assert_eq!(
            focused_clear_plan(&facts("AXTextField", Some("AXSecureTextField"), true, true, None, Some(6))),
            FocusedClear::SelectAll { chars: 6 }
        );
        assert_eq!(
            focused_clear_plan(&facts("AXSecureTextField", None, true, false, None, None)),
            FocusedClear::Keystrokes,
            "a secure field with no selection range falls through to the text-system keys"
        );
        assert_eq!(
            focused_clear_plan(&facts("AXSecureTextField", None, true, false, Some(""), None)),
            FocusedClear::AlreadyEmpty,
            "an empty NSSecureTextField reads AXValue \"\" and reports no character count"
        );
        assert_eq!(
            focused_clear_plan(&facts("AXTextField", Some("AXSecureTextField"), false, false, Some("••••••"), None)),
            FocusedClear::Keystrokes,
            "bullets mean the secure field still holds text"
        );
        assert_eq!(
            focused_clear_plan(&facts("AXTextField", Some("AXSecureTextField"), false, false, Some(""), Some(4))),
            FocusedClear::Keystrokes,
            "a secure field reporting AXValue \"\" still has text when the character count says so"
        );
        // Web area / button: do not write AXValue (that can blank the page).
        assert_eq!(
            focused_clear_plan(&facts("AXWebArea", None, true, false, Some("<html>"), None)),
            FocusedClear::Keystrokes
        );
        assert_eq!(
            focused_clear_plan(&facts("AXButton", None, true, false, Some("Approve"), None)),
            FocusedClear::Keystrokes
        );
        // Text area whose value is not settable but whose selection is.
        assert_eq!(
            focused_clear_plan(&facts("AXTextArea", None, false, true, Some("draft"), None)),
            FocusedClear::SelectAll { chars: ax_range_len("draft") }
        );
        assert_eq!(ax_range_len("é"), 1);
        assert_eq!(ax_range_len("😀"), 2, "AX ranges count UTF-16 units");
    }

    #[test]
    fn a_web_text_area_is_cleared_with_keys_so_its_page_hears_of_it() {
        let web = |value, count| FocusedText { web_text_area: true, ..facts("AXTextArea", None, true, true, Some(value), count) };
        assert_eq!(focused_clear_plan(&web("draft", Some(5))), FocusedClear::Keystrokes);
        assert_eq!(focused_clear_plan(&web("draft", None)), FocusedClear::Keystrokes);
        // Nothing to tell the page when there is nothing to clear.
        assert_eq!(focused_clear_plan(&web("", Some(0))), FocusedClear::AlreadyEmpty);
    }

    #[test]
    fn a_clear_is_confirmed_only_when_the_field_is_visibly_empty() {
        assert!(clear_confirmed(Some(0), Some("")));
        assert!(clear_confirmed(Some(0), None));
        // "" with no count is empty for a plain field and for NSSecureTextField.
        assert!(clear_confirmed(None, Some("")), "an empty secure field reads AXValue \"\"");
        assert!(!clear_confirmed(None, None), "an unreadable value is not proof the field is empty");
        assert!(!clear_confirmed(Some(3), Some("")));
        assert!(!clear_confirmed(Some(0), Some("left")), "a leftover value contradicts a zero count");
        assert!(!clear_confirmed(None, Some("left")));
        assert!(!clear_confirmed(None, Some("••••••")), "bullets are a holding secure field");
        assert!(!clear_confirmed(Some(6), None));
        assert!(!clear_confirmed(Some(4), Some("")), "a non-zero count overrides AXValue \"\"");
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
