use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use crate::engine::input::readback::Typed;
use tokio::time::timeout;
use async_trait::async_trait;
use ghost_cache::uia_mirror::{UiaCache, SnapshotDelta, Snapshot, CacheStats};
use ghost_cache::{LocatorCache, LocatorCacheStats};
use ghost_cache::locator_cache::LocatorKey;
use ghost_intent::compiler::{CompiledIntent, IntentCompiler, Op};
use ghost_intent::error::IntentError;
use ghost_intent::executor::{FsmExecutor, IntentResult, IntentState, OpsDispatcher};
use crate::engine::capture::idle::IdleDetector;
use crate::engine::{
    capture::{capture_screen, capture_region_raw, compute_verification},
    input::hotkey::{register_emergency_stop, is_stopped, reset_stop},
    input::keyboard::{key_down as core_key_down, key_up as core_key_up, name_to_vk, press_key},
    input::mouse::{
        hover as core_hover, right_click as core_right_click,
        double_click as core_double_click, drag as core_drag, scroll as core_scroll,
    },
    process::launch as proc_launch,
    system::{
        get_clipboard as core_get_clipboard, restore_clipboard as core_restore_clipboard,
        set_clipboard as core_set_clipboard,
    },
    uia::{
        init_com, ComGuard, EventBus,
        tree::{UiaTree, WindowInfo, WindowState, list_windows as core_list_windows,
               focus_window as core_focus_window, set_window_state},
    },
};
use ghost_ground::engine::{GroundingEngine, GroundingStats, LocateMode};
use ghost_ground::types::{Grounded, Target, Tier};
use crate::{
    locator::By,
    error::{GhostError, Result},
    tiers::{CacheTier, UiaTier, OcrTier, VlmTier, foreground_hwnd},
};
#[cfg(feature = "yolo")]
use crate::tiers::YoloTier;

/// A window's title, for click verification. Off Windows there is no cheap
/// equivalent, so the title signal never fires there and the element state and
/// pixels decide alone.
#[cfg(windows)]
fn window_title_of(hwnd: isize) -> String {
    ghost_core::system::observer::window_title(windows::Win32::Foundation::HWND(hwnd as *mut _))
}

#[cfg(not(windows))]
fn window_title_of(_hwnd: isize) -> String {
    String::new()
}

/// Where a text read comes from: the resolved handle when there is one and the
/// engine can read by handle (Windows), otherwise the title, otherwise the
/// foreground scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadScope<'a> {
    Handle(isize),
    Title(&'a str),
    Foreground,
}

fn read_scope(window: Option<&str>, hint: Option<isize>, handle_reads: bool) -> ReadScope<'_> {
    match (hint, window) {
        (Some(h), _) if handle_reads => ReadScope::Handle(h),
        (_, Some(w)) => ReadScope::Title(w),
        (_, None) => ReadScope::Foreground,
    }
}

/// What `click_at_background` knows about the window at a click point, for
/// deciding whether a coordinate click may be posted to it.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows click_at path; tested everywhere
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cover {
    /// Top-level window at the point.
    pub hwnd: isize,
    pub pid: u32,
    /// Its owner chain (GW_OWNER), nearest first.
    pub owners: Vec<isize>,
    /// Its process is one Ghost launched (in this server's job).
    pub launched_by_ghost: bool,
    /// The window the call was resolved to (anchor or `window=`), and its pid.
    pub target: isize,
    pub target_pid: u32,
}

/// Whether a coordinate click may be posted to the window covering the point.
/// Yes for the target itself, a window of the target's process (a second
/// window, a dialog), a window the target owns (menus, dropdowns, tooltips),
/// or a process Ghost launched. Anything else is someone else's window lying
/// over the target: the review probe delivered 10 clicks to the terminal
/// hosting the session that way (docs/benches/2026-11-25-final).
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows click_at path; tested everywhere
pub(crate) fn cover_allowed(cover: &Cover) -> bool {
    cover.hwnd == cover.target
        || (cover.pid != 0 && cover.pid == cover.target_pid)
        || cover.owners.contains(&cover.target)
        || cover.launched_by_ghost
}

/// Whether a coordinate click falls back to UIA Invoke: only when no child
/// control was under the point to post to (windowless content) and the posted
/// click showed no effect. Invoking after a delivered click pressed it twice.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows click_at path; tested everywhere
pub(crate) fn invoke_fallback_due(windowless: bool, verified: Option<bool>) -> bool {
    windowless && verified != Some(true)
}

/// The top-level window containing `hwnd` (itself when it is one).
#[cfg(windows)]
fn root_window(hwnd: isize) -> isize {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let r = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT).0 as isize };
    if r == 0 { hwnd } else { r }
}

/// The deepest visible child window of `root` under screen point (x, y), or
/// `root` when there is none (windowless content).
#[cfg(windows)]
pub(crate) fn deepest_child_at(root: isize, x: i32, y: i32) -> isize {
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{ChildWindowFromPointEx, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT};
    let mut cur = root;
    for _ in 0..16 {
        let mut pt = POINT { x, y };
        let child = unsafe {
            if !ScreenToClient(HWND(cur as *mut _), &mut pt).as_bool() {
                break;
            }
            ChildWindowFromPointEx(HWND(cur as *mut _), pt, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT).0 as isize
        };
        if child == 0 || child == cur {
            break;
        }
        cur = child;
    }
    cur
}

/// The titles a coordinate click's effect can show in: the clicked top-level
/// window's and its owner's. A popup, dropdown or dialog usually acts on its
/// owner - the testbed popup's "Ping" read verified 1/20 while watching only
/// the popup itself.
#[cfg(windows)]
pub(crate) fn titles_of(root: isize) -> (String, String) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindow, GW_OWNER};
    let owner = unsafe { GetWindow(HWND(root as *mut _), GW_OWNER) }
        .map(|o| o.0 as isize)
        .unwrap_or(0);
    (window_title_of(root), if owner != 0 { window_title_of(owner) } else { String::new() })
}

/// A coordinate click's effect on its top-level window, polled like an
/// element click (see `click_verify`): the window's and its owner's titles on
/// every poll, whole-window persisting pixels at 80 ms. There is no element,
/// so no UIA state signal.
#[cfg(windows)]
async fn poll_point_effect(
    root: isize,
    before: &Option<(Vec<u8>, usize, usize)>,
    title_before: &(String, String),
) -> (Option<bool>, Option<crate::click_verify::Signal>) {
    let mut outcome = (None, None);
    let dispatched = tokio::time::Instant::now();
    for (i, at) in crate::click_verify::POLL_AT_MS.into_iter().enumerate() {
        tokio::time::sleep_until(dispatched + Duration::from_millis(at)).await;
        let slow = crate::click_verify::slow_signals_due(i);
        let pixels = if slow { crate::click_verify::pixel_effect_async(root, before).await } else { None };
        outcome = crate::click_verify::decide(&titles_of(root) != title_before, false, pixels);
        if outcome.0 == Some(true) {
            break;
        }
    }
    outcome
}

/// The refusal for a coordinate click whose point is covered by another
/// process's window: "element not interactable" (code -32002, whose hint
/// already says "disabled or covered"), not a vision error.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows click_at path; tested everywhere
fn cover_refusal(x: i32, y: i32, cover_title: &str, cover_pid: u32, target_title: &str) -> GhostError {
    GhostError::ElementNotInteractable {
        element: format!("the point ({x},{y}) in '{target_title}'"),
        reason: format!(
            "it is covered by '{cover_title}' (pid {cover_pid}), a window of another process lying over the \
             target; nothing was sent. Pass hwnd=<the target's hwnd> to post to the target itself (that path is \
             occlusion-proof), or bring the target into view"
        ),
    }
}

/// The [`Cover`] facts for the window at a click point.
#[cfg(windows)]
fn cover_at(at: isize, target: isize) -> Cover {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetWindow, GA_ROOT, GW_OWNER};
    let top = unsafe { GetAncestor(HWND(at as *mut _), GA_ROOT).0 as isize };
    let top = if top == 0 { at } else { top };
    let mut owners = Vec::new();
    let mut h = top;
    for _ in 0..8 {
        match unsafe { GetWindow(HWND(h as *mut _), GW_OWNER) } {
            Ok(o) if !o.is_invalid() => {
                h = o.0 as isize;
                owners.push(h);
            }
            _ => break,
        }
    }
    let pid = crate::engine::system::window_pid(top);
    Cover {
        hwnd: top,
        pid,
        owners,
        launched_by_ghost: pid != 0 && ghost_browser::launch::job::is_bound_to_this_process(pid),
        target,
        target_pid: crate::engine::system::window_pid(target),
    }
}

/// Why [`pick_window`] found no window to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickMiss {
    /// The resolved window has closed since the target was resolved.
    HintGone,
    /// The resolved window is minimised; background input cannot drive it.
    HintMinimized,
    /// No handle came with the call and no visible window's title matches.
    NoTitleMatch,
}

impl PickMiss {
    fn explain(self, verb: &str, window: &str) -> GhostError {
        match self {
            PickMiss::HintGone => GhostError::ProcessNotFound {
                name: format!(
                    "the window resolved for '{window}' ({verb} background: it has closed; nothing was sent, \
                     and another window with a matching title is not used in its place)"
                ),
            },
            PickMiss::HintMinimized => GhostError::ElementNotInteractable {
                element: format!("window '{window}'"),
                reason: format!(
                    "{verb} background: it is minimized and can't be driven in the background; restore it \
                     with ghost_window op=state state=restore"
                ),
            },
            PickMiss::NoTitleMatch => GhostError::Vision(format!(
                "{verb} background: no visible window matching '{window}' (minimized windows can't be \
                 driven in background)"
            )),
        }
    }
}

/// The window a background verb drives. With a handle the caller already
/// resolved (the MCP layer's `_target_hwnd`), exactly that window: an error if
/// it has closed or is minimised. Only without a handle, the first visible
/// window whose title contains `title`.
///
/// `ghost_key` and the Ctrl+C/X/V/A/Z edit commands used to take only the title
/// and re-resolve it by first substring match in z-order, so with the anchor on
/// "Ghost Key Bed" and a window "Ghost Key Bed 2" in front, the key went to the
/// second while the response named the first (3/3,
/// docs/benches/2026-11-25-final/review-run2..4).
fn pick_window<'a>(windows: &'a [WindowInfo], title: &str, hint: Option<isize>) -> std::result::Result<&'a WindowInfo, PickMiss> {
    if let Some(h) = hint {
        // A handle was resolved for this call: that window or nothing. Falling
        // back to a title match here would hand the input to whichever other
        // window's title contains the target's - the decoy bug - exactly when
        // the target has just closed.
        return match windows.iter().find(|w| w.hwnd == h) {
            Some(w) if w.state == "minimized" => Err(PickMiss::HintMinimized),
            Some(w) => Ok(w),
            None => Err(PickMiss::HintGone),
        };
    }
    let ql = title.to_lowercase();
    windows
        .iter()
        .find(|w| w.name.to_lowercase().contains(&ql) && w.state != "minimized")
        .ok_or(PickMiss::NoTitleMatch)
}

/// Poll a posted click's effect on a user-desktop window (see `click_verify`):
/// the title on every poll, the element's UIA name/value and the whole window's
/// pixels (persisting across a second capture) at 80 ms. Returns at the first
/// signal that moved unless `full_settle`, which waits the whole 80 ms - a UIA
/// Invoke fallback can activate the window late, and the foreground guard that
/// follows must not look before that. The element is taken by value and handed
/// back: it is not `Sync`, so a reference to it cannot live across an await in
/// a future that must be `Send`.
async fn poll_click_effect(
    hwnd: isize,
    el: crate::GhostElement,
    before: &Option<(Vec<u8>, usize, usize)>,
    title_before: &str,
    state_before: &(String, String),
    full_settle: bool,
) -> ((Option<bool>, Option<crate::click_verify::Signal>), crate::GhostElement) {
    let mut outcome = (None, None);
    let dispatched = tokio::time::Instant::now();
    for (i, at) in crate::click_verify::POLL_AT_MS.into_iter().enumerate() {
        tokio::time::sleep_until(dispatched + Duration::from_millis(at)).await;
        let slow = crate::click_verify::slow_signals_due(i);
        let pixels = if slow { crate::click_verify::pixel_effect_async(hwnd, before).await } else { None };
        outcome = crate::click_verify::decide(
            window_title_of(hwnd) != title_before,
            slow && &(el.name(), el.get_text()) != state_before,
            pixels,
        );
        if outcome.0 == Some(true) && !full_settle {
            break;
        }
    }
    (outcome, el)
}

/// Did the pointer stay put across an action?
///
/// Both readings are `Option` because pointer position is not knowable on every
/// platform: under Wayland neither the RemoteDesktop portal nor uinput will
/// report it. `None` therefore means *unknown*, not *moved*.
///
/// Reporting `true` when the position is unknown is correct for the case this
/// guards. Background dispatch on Linux is an AT-SPI action, which drives the
/// control through its own toolkit and has no pointer involvement at all -- so
/// there is nothing that could have moved it. On Windows, and on Linux under
/// X11, both readings are real and compared exactly.
fn cursor_unchanged(before: Option<(i32, i32)>, after: Option<(i32, i32)>) -> bool {
    match (before, after) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Chromium and Electron windows report the `chrome_widgetwin_*` class. Their
/// accessibility tree is built lazily, so a first lookup that misses is worth
/// one retry. Windows-only knowledge; elsewhere nothing is treated as Chromium.
#[cfg(windows)]
fn is_chromium_window(hwnd: isize) -> bool {
    crate::hidden::is_chromium_window(hwnd)
}

#[cfg(not(windows))]
fn is_chromium_window(_hwnd: isize) -> bool {
    false
}

pub struct Region;

impl Region {
    pub fn full() -> Self {
        Region
    }
}

/// May WM_SETTEXT type into this windowed control? See
/// `ghost_core::input::settext_allowed`; other platforms have no caption trap.
fn settext_ok(ctrl: isize, control_type: u32) -> bool {
    #[cfg(windows)]
    return crate::engine::input::may_settext(ctrl, control_type);
    #[cfg(not(windows))]
    {
        let _ = (ctrl, control_type);
        true
    }
}

/// Read-back is the only honest verification of a type. Providers update their
/// accessible value asynchronously (Chromium's AX tree in particular), so poll
/// briefly instead of judging one stale read. Judged against the value read
/// before the dispatch (see `judge_typed`); `None` when there is nothing to
/// judge. Returns at once on `Landed`, early on a `Reformatted` value that has
/// held still for three reads (a reformatting field never reads `Landed`), and
/// otherwise at the deadline.
async fn read_back_matches(
    el: crate::GhostElement,
    before: &str,
    want: &str,
    replace: bool,
) -> (crate::GhostElement, Option<Typed>) {
    poll_read_back(el, |e| e.typed_value(), before, want, replace).await
}

/// [`read_back_matches`] over any value source. The source is owned and
/// handed back, so no borrow of it is held across an await (a GhostElement is
/// not Sync).
async fn poll_read_back<E>(
    mut src: E,
    read: impl Fn(&mut E) -> String,
    before: &str,
    want: &str,
    replace: bool,
) -> (E, Option<Typed>) {
    let deadline = std::time::Instant::now() + Duration::from_millis(600);
    let mut last: Option<String> = None;
    let mut still = 0;
    loop {
        let now = read(&mut src);
        let verdict = crate::engine::input::readback::judge_typed(before, &now, want, replace);
        // Only a Reformatted value may end the poll by holding still: a
        // Changed one can be a partial read ("he" of "hello") that Chromium's
        // AX tree shows for longer than three reads, so it polls to the deadline.
        match verdict {
            None | Some(Typed::Landed) => return (src, verdict),
            Some(Typed::Reformatted) if last.as_deref() == Some(now.as_str()) => still += 1,
            Some(_) => still = 0,
        }
        if still >= 3 || std::time::Instant::now() >= deadline {
            return (src, verdict);
        }
        last = Some(now);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The background type ladder's rule: posted keystrokes follow the first rung
/// only when it dispatched nothing (`None`) or left the field unchanged. After
/// a visible change a second dispatch would type the text twice.
fn posted_keys_may_follow(first: Option<Typed>) -> bool {
    first.is_none_or(Typed::may_try_next)
}

/// How a typing read-back maps to `(verified, note)`. `Reformatted` is
/// verified: the text is in the field, in the app's own format.
fn typed_verdict(outcome: Option<Typed>) -> (Option<bool>, Option<&'static str>) {
    match outcome {
        None => (None, Some("the text is empty, so there is nothing to read back - confirm the field by other means")),
        Some(Typed::Landed) => (Some(true), None),
        Some(Typed::Reformatted) => (Some(true), Some("the field reformatted the text (autocomplete, formatting or trimming); it holds the typed text but not verbatim - not retyped")),
        Some(Typed::Changed) => (Some(false), Some("the field changed but does not read back the typed text (partial landing or an input mask) - not retyped, to avoid doubling it; read the field to confirm")),
        Some(Typed::Unchanged) => (Some(false), Some("the field did not change - the text did not land")),
    }
}

/// Why a type into a web text area is not reported verified: see
/// `GhostElement::is_web_text_area`.
const WEB_TEXT_AREA_NOTE: &str = "the text is in the page's DOM, but this web text area may be a contenteditable element, which gets no input event from an accessibility write, so the page's own script may not have seen it - UNVERIFIED for the page; text with no line break or tab is sent as real key events when the field is in front and focused";

/// Whether typing `text` as key events only inserts it. A line break is typed
/// as Return, which sends the half-written message in most chat boxes, and a
/// tab moves the focus, so the rest would land in another field.
fn keys_only_insert(text: &str) -> bool {
    !text.contains(['\n', '\r', '\t'])
}

/// The foreground type's read-back: the `verified` verdict, its note, and
/// whether the field read exactly as before (the one case worth retyping).
struct TypedBack {
    verified: Option<bool>,
    note: Option<String>,
    unchanged: bool,
}

/// Whether the foreground type verifies by reading the field back instead of
/// by a screen change. macOS only: its AXValue is the field's real text, so a
/// write the app swallowed reads back as unchanged. The other engines keep the
/// screen-change check until their own read-back is proven the same way. A
/// field with no readable value (`false`) falls back to the screen change.
fn reads_back_type(el: &crate::GhostElement) -> bool {
    #[cfg(target_os = "macos")]
    {
        el.is_editable() && el.value_readable()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = el;
        false
    }
}

/// A secure field hides its value: AXValue reads one bullet per UTF-16 unit
/// typed, or `""` when the field is empty (`NSSecureTextField` does not use
/// `""` to mean "hidden"). The count is a weak signal, not a read-back, so a
/// matching count is reported as `null` (not verified, not failed) and a
/// wrong one as `false`.
fn secure_typed_verdict(before: &str, after: &str, want: &str) -> (Option<bool>, String) {
    let (had, has, typed) = (before.chars().count(), after.chars().count(), want.encode_utf16().count());
    if typed == 0 {
        return (None, "the text is empty, so there is nothing to read back - confirm the field by other means".into());
    }
    if has == 0 {
        return (Some(false), "secure field: it is empty after the write - the text did not land".into());
    }
    if has != typed {
        return (Some(false), format!("secure field: {has} characters are present but {typed} were typed - the text did not land as typed"));
    }
    let same = if had == typed { "; it held the same number before, so this cannot tell the write from the old value" } else { "" };
    (None, format!("secure field: the OS hides its value, so the text cannot be read back; {has} characters are present, matching the {typed} typed{same} - UNVERIFIED"))
}

/// Read a field back after a foreground type and judge it (see [`TypedBack`]).
/// The element is handed back, as [`read_back_matches`] does.
async fn read_back_typed(el: crate::GhostElement, secure: bool, before: &str, want: &str) -> (crate::GhostElement, TypedBack) {
    if secure {
        // The count settles with the write; a few reads cover a slow app.
        let n = want.encode_utf16().count();
        let mut now = el.typed_value();
        for _ in 0..8 {
            if now.chars().count() == n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            now = el.typed_value();
        }
        let (verified, note) = secure_typed_verdict(before, &now, want);
        return (el, TypedBack { verified, note: Some(note), unchanged: false });
    }
    let (el, outcome) = read_back_matches(el, before, want, true).await;
    let (verified, note) = typed_verdict(outcome);
    (el, TypedBack { verified, note: note.map(String::from), unchanged: outcome == Some(Typed::Unchanged) })
}

/// Upper bound on the on-device WinRT OCR call (typical cost is 50-200ms).
const OCR_TIMEOUT_MS: u64 = 3000;

/// The modifier of the standard edit and browser shortcuts (paste, address
/// bar): Command on macOS, where Ctrl+V and Ctrl+L do nothing in most apps,
/// and Ctrl everywhere else.
const SHORTCUT_MODIFIER: &str = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };

/// Post-action verification polling schedule (ms between captures). Total worst
/// case ~240ms for actions with no visible effect; fast path exits at first
/// detected change (~40ms), so instant UI stays instant while async renders
/// (web/Electron) get time to paint before we declare "nothing changed".
const VERIFY_POLL_MS: [u64; 3] = [40, 80, 120];

pub struct GhostSession {
    timeout_ms: u64,
    tree: UiaTree,
    cache: Arc<UiaCache>,
    /// In-session in-memory locator cache. Validated via ElementFromPoint on hit.
    locator_cache: LocatorCache,
    /// Reflection ring buffer: records recent grounding/action failures so the
    /// next VLM prompt can be prefixed with a negative hint.
    /// Mutex rather than RefCell: the session is shared across concurrently
    /// executing MCP request tasks. Held only for short push/read operations.
    pub reflection: Mutex<crate::reflection::ReflectionBuffer>,
    /// Cumulative grounding cascade telemetry. Mutex because `ground()` takes
    /// `&self` from concurrent request tasks and needs to mutate stats.
    grounding_stats: Mutex<GroundingStats>,
    /// Keeps COM initialized for the session lifetime - calls CoUninitialize on drop.
    _com_guard: ComGuard,
    /// Persistent shell sessions (ghost_shell op=open/send/read/kill).
    pub(crate) shells: Mutex<crate::shell::ShellRegistry>,
    /// Browsers and tabs opened by this session (see `registries.rs`).
    pub(crate) browsers: tokio::sync::Mutex<crate::registries::BrowserRegistry>,
    /// Isolated desktops keyed by caller id. Windows only; a desktop's worker
    /// thread outlives any single tool call.
    #[cfg(windows)]
    pub(crate) desktops:
        tokio::sync::Mutex<std::collections::HashMap<String, Arc<ghost_core::DesktopSession>>>,
    /// The window unanchored verbs act on (see `target.rs`): the last window the
    /// agent named or launched. Never the human's foreground by accident.
    pub(crate) anchor: Mutex<Option<crate::target::WindowTarget>>,
    /// Titles the anchored window has carried this session, so a query by a
    /// title it no longer shows still resolves to it (see `target.rs`).
    pub(crate) anchor_titles: Mutex<Vec<String>>,
    /// pid -> DevTools port memo for CDP routing (see `cdp_route.rs`).
    pub(crate) cdp_ports: Mutex<crate::cdp_route::CdpPortCache>,
    /// Consecutive identical `"Element not found"` lookups (see `lookup_guard`).
    lookup_guard: Mutex<crate::lookup_guard::LookupGuard>,
}

impl GhostSession {
    /// Create a new automation session.
    /// Initializes COM, registers the Ctrl+Alt+G emergency stop hotkey, and creates the UIA tree.
    pub fn new() -> Result<Self> {
        let com_guard = init_com().map_err(GhostError::Core)?;
        register_emergency_stop().map_err(GhostError::Core)?;
        // The browser crate cannot read the stop itself; give it the check so
        // its page-changing calls refuse while stopped.
        ghost_browser::set_stop_check(is_stopped);
        ghost_browser::set_stop_text(crate::error::stop_refusal);
        let tree = UiaTree::new().map_err(GhostError::Core)?;

        // Report the optional built-in vision tier (presence only, never values).
        // Ghost needs no key: the model driving it reads ghost_see and
        // ghost_screenshot itself. A key only powers the *_by_description tools.
        // Only GHOST_VISION_API_KEY (or a keyless GHOST_VISION_BASE_URL) enables
        // it; ambient OPENAI/NVIDIA/ANTHROPIC keys are ignored, so a screenshot
        // is never sent to a cloud provider because of an unrelated key.
        match crate::vision::vision_enabled_by() {
            None => eprintln!(
                "[ghost-session] built-in vision tier: off. Not needed - the model driving Ghost reads ghost_see and ghost_screenshot itself. Only ghost_locate_by_description, ghost_click_by_description and ghost_type_by_description use this tier; to enable it set GHOST_VISION_API_KEY (any OpenAI-compatible endpoint, with GHOST_VISION_BASE_URL and GHOST_VISION_MODEL; GHOST_VISION_PROVIDER=anthropic for Anthropic). OPENAI_API_KEY, NVIDIA_API_KEY and ANTHROPIC_API_KEY alone do not enable it."
            ),
            Some(src) => eprintln!(
                "[ghost-session] built-in vision tier: on ({} set; GHOST_VISION_PROVIDER={})",
                src,
                std::env::var("GHOST_VISION_PROVIDER")
                    .ok()
                    .as_deref()
                    .unwrap_or("auto"),
            ),
        }

        Ok(Self {
            timeout_ms: 5000,
            tree,
            cache: Arc::new(UiaCache::new()),
            locator_cache: LocatorCache::new(),
            reflection: Mutex::new(crate::reflection::ReflectionBuffer::default()),
            grounding_stats: Mutex::new(GroundingStats::default()),
            _com_guard: com_guard,
            shells: Mutex::new(crate::shell::ShellRegistry::new()),
            browsers: tokio::sync::Mutex::new(crate::registries::BrowserRegistry::default()),
            #[cfg(windows)]
            desktops: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            anchor: Mutex::new(None),
            anchor_titles: Mutex::new(Vec::new()),
            cdp_ports: Mutex::new(crate::cdp_route::CdpPortCache::default()),
            lookup_guard: Mutex::new(crate::lookup_guard::LookupGuard::default()),
        })
    }

    /// Run `f` against this session's element-lookup streak. The lock is not
    /// held across an await: record the outcome after the lookup has returned.
    pub fn with_lookup_guard<R>(&self, f: impl FnOnce(&mut crate::lookup_guard::LookupGuard) -> R) -> R {
        let mut guard = self.lookup_guard.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    }

    /// Return a structural delta between the current screen snapshot and `since_seq`.
    /// Pass `since_seq = None` to get the full current snapshot as a delta.
    pub async fn describe_screen_delta(
        &self,
        window: Option<&str>,
        since_seq: Option<u64>,
    ) -> Result<SnapshotDelta> {
        self.cache.snapshot_delta(window, since_seq).map_err(Into::into)
    }

    /// Return UIA mirror cache statistics (snapshots served, history hit rate, etc).
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Return locator cache hit/miss/invalidation statistics.
    pub fn locator_cache_stats(&self) -> LocatorCacheStats {
        self.locator_cache.stats()
    }

    /// Invalidate the UIA cache. Next describe_screen_delta returns a full snapshot.
    pub fn cache_invalidate(&self) {
        self.cache.invalidate();
    }

    /// Poll `condition` (a JSONLogic expression) against session state every `poll_ms`
    /// until it evaluates true or `timeout_ms` elapses.
    ///
    /// State exposed to the condition: `{ "cache_seq": u64, "last_error": Option<String> }`.
    pub async fn wait_until(
        &self,
        condition: serde_json::Value,
        timeout_ms: u64,
        poll_ms: u64,
    ) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        let start = std::time::Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let poll = Duration::from_millis(poll_ms.max(10));
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            let state = serde_json::json!({
                "cache_seq": self.cache.seq(),
                "last_error": serde_json::Value::Null,
            });
            let v = ghost_intent::jsonlogic::eval(&condition, &state)
                .map_err(GhostError::from)?;
            if v.as_bool() == Some(true) {
                return Ok(());
            }
            if start.elapsed() >= deadline {
                return Err(GhostError::Timeout { action: "wait_until".into(), ms: timeout_ms });
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// Wait for the screen to settle: `stable_frames` consecutive identical captures.
    /// `window` is currently informational; DXGI duplication is full-desktop.
    pub async fn wait_for_idle(
        &self,
        _window: Option<&str>,
        stable_frames: u32,
        timeout_ms: u64,
    ) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        let detector = IdleDetector::new().map_err(GhostError::Core)?;
        detector.wait_stable(stable_frames, timeout_ms).await.map_err(GhostError::Core)
    }

    /// Apply a freshly walked snapshot into the cache. Used by walker-driven refresh paths.
    pub fn apply_snapshot(&self, snap: Snapshot) {
        self.cache.apply_snapshot(snap);
    }

    /// Override the per-action timeout (default: 5000ms).
    pub fn with_timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = ms;
        self
    }

    /// Build the locator cache key for a `By` variant, scoped to the current foreground HWND.
    /// MEDIUM-6: include hwnd so entries from different windows can't collide.
    fn by_to_cache_key(by: &By) -> Option<LocatorKey> {
        let hwnd = crate::engine::system::foreground_window();
        match by {
            By::Name(n) => Some(LocatorKey::with_hwnd(hwnd, "*", n.as_str())),
            By::Role(r) => Some(LocatorKey::with_hwnd(hwnd, r.as_str(), "*")),
            By::Description(_) => None,
        }
    }

    /// Find the first element matching the locator, retrying until timeout.
    ///
    /// Fast path (T1.5): on each attempt, checks the in-session locator cache
    /// first. If the cache has a rect for this (role, name) key, validates it
    /// via `IUIAutomation::ElementFromPoint(center_of_rect)`. If the returned
    /// element's name/role still matches, returns it immediately without walking
    /// the UIA tree. On mismatch, invalidates the cache entry and falls through
    /// to the normal walk.
    ///
    /// After a successful walk, upserts the result into the locator cache and
    /// advances `cache_seq` (via `apply_snapshot`) so `wait_until` conditions
    /// on `cache_seq` actually progress.
    ///
    /// Tries the foreground window subtree first (fast path); only falls back
    /// to a full desktop walk if the target isn't in the focused window.
    /// Polling backs off: 25ms while warm, 75ms after 1s, 150ms after 3s.
    /// `By::Description` is handled by `find_by_description` (vision fallback).
    #[tracing::instrument(skip(self), fields(timeout_ms = self.timeout_ms))]
    pub async fn find(&self, by: By) -> Result<crate::GhostElement> {
        if let By::Description(desc) = &by {
            return Err(GhostError::Vision(format!(
                "By::Description not supported by find(); use find_by_description() or click_by_description() to get coordinates. desc={desc}"
            )));
        }
        if is_stopped() {
            return Err(GhostError::Stopped);
        }
        let action = by.to_string();
        let ms = self.timeout_ms;
        let started = std::time::Instant::now();
        let cache_key = Self::by_to_cache_key(&by);

        let bus = EventBus::global();
        let result = timeout(Duration::from_millis(ms), async {
            let mut attempt: u32 = 0;
            let mut last_seq = bus.seq();
            loop {
                if is_stopped() {
                    return Err(GhostError::Stopped);
                }
                let lookup_started = std::time::Instant::now();

                // --- Locator cache fast path ---
                if let Some(ref key) = cache_key {
                    if let Some(hit) = self.locator_cache.lookup(key) {
                        let (cx, cy) = hit.center;
                        // Validate: element at that point must still match.
                        let validated = match self.tree.element_from_point(cx, cy).map_err(GhostError::Core)? {
                            Some(el) => {
                                let matches = match &by {
                                    // MEDIUM-7: equality for cache validation - contains can match wrong element
                                    By::Name(n) => el.name().to_lowercase() == n.to_lowercase(),
                                    By::Role(r) => {
                                        let role = crate::engine::uia::element::role_id_to_name(el.control_type());
                                        // Must accept the same aliases the original walk accepted.
                                        // A WinUI text area cached for role=edit reports "document";
                                        // an exact-only check rejected it on EVERY revalidation, so
                                        // the entry was invalidated and re-walked on every call -
                                        // a cache that could never hit for WinUI apps.
                                        role == r.as_str()
                                            || crate::engine::uia::tree::role_alias_matches(r.as_str(), role)
                                    }
                                    By::Description(_) => false,
                                };
                                if matches { Some(el) } else { None }
                            }
                            None => None,
                        };
                        match validated {
                            Some(el) => {
                                tracing::debug!(attempt, "locator cache HIT");
                                return Ok(crate::GhostElement::new(el));
                            }
                            None => {
                                // Stale cache entry - invalidate and fall through to walk.
                                tracing::debug!("locator cache STALE, invalidating");
                                self.locator_cache.invalidate(key);
                            }
                        }
                    }
                }

                // --- Normal UIA tree walk ---
                let found = match &by {
                    By::Name(n) => self.tree.find_by_name_fast(n).map_err(GhostError::Core)?,
                    By::Role(r) => self.tree.find_by_role_fast(r).map_err(GhostError::Core)?,
                    By::Description(_) => unreachable!("filtered above"),
                };
                let lookup_us = lookup_started.elapsed().as_micros();
                if let Some(el) = found {
                    tracing::debug!(attempt, lookup_us, "find hit");
                    // Upsert rect into locator cache and advance cache_seq.
                    if let Some(ref key) = cache_key {
                        if let Some(rect) = el.bounding_rect() {
                            self.locator_cache.upsert(key.clone(), (rect.left, rect.top, rect.right, rect.bottom));
                            // HIGH-3: bump_seq instead of apply_snapshot(empty) - advancing seq
                            // without corrupting nodes or archiving the snapshot.
                            self.cache.bump_seq();
                        }
                    }
                    return Ok(crate::GhostElement::new(el));
                }
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let backoff = if elapsed_ms < 1000 { 25 }
                              else if elapsed_ms < 3000 { 75 }
                              else { 150 };
                attempt += 1;
                if let Ok(s) = bus.wait_for_change(last_seq, backoff).await {
                    last_seq = s;
                    // Debounce: content-change hooks (VALUECHANGE/REORDER/SHOW)
                    // can burst; coalesce before paying for another UIA walk.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await;

        match result {
            Ok(r) => r,
            Err(_elapsed) => {
                tracing::warn!(action = %action, "find timeout, capturing screenshot");
                // Capture is blocking (GDI on Windows, X11/portal on Linux) and
                // the MCP server runs a current-thread runtime, so doing it
                // inline freezes every other call. Matches the wrapped sites below.
                let screenshot = tokio::task::spawn_blocking(capture_screen).await.ok().and_then(|r| r.ok());
                Err(GhostError::ElementNotFound {
                    query: action,
                    screenshot,
                })
            }
        }
    }

    /// Vision fallback: locate a UI element by natural-language description.
    /// Captures a tight ROI of the foreground window, downscales + JPEG-encodes,
    /// asks Claude for the center pixel, and returns absolute screen coords.
    /// Requires `GHOST_VISION_API_KEY` (see vision.rs). Override model via `GHOST_VISION_MODEL`
    /// (default: claude-haiku-4-5; ~5x faster than Opus for "where is X" queries).
    ///
    /// If the reflection buffer contains previous failures, a negative hint is
    /// prepended to the description before sending to the VLM so the model
    /// avoids repeating the same mistake.
    /// Set-of-Marks grounding: overlay numbered badges on the foreground window's
    /// detected (UIA) elements, send the marked screenshot to the VLM, and have it
    /// pick the badge NUMBER matching the description. Maps the number back to the
    /// element's exact rect center. Far more reliable than asking the model to
    /// regress raw pixel coordinates. Returns None when there are no candidate
    /// elements to mark (caller then falls back to coordinate regression).
    /// Collect Set-of-Marks candidates for the foreground window: the marked JPEG,
    /// the candidate absolute rects, and their labels. Shared by SoM grounding and
    /// the debug tool. Returns None when there are no markable elements.
    async fn build_marks(&self)
        -> Result<Option<(Vec<u8>, Vec<(i32, i32, i32, i32)>, Vec<String>)>> {
        let rect = self.foreground_window_rect()
            .ok_or_else(|| GhostError::Vision("no foreground window for vision crop".into()))?;
        let els = self.tree.describe_screen_fast().map_err(GhostError::Core)?;
        // Keep on-window, non-degenerate elements; cap so badges stay legible and
        // the prompt stays small.
        const MAX_MARKS: usize = 50;
        let mut candidates: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for e in &els {
            if e.right <= e.left || e.bottom <= e.top { continue; }
            if e.left < rect.0 - 2 || e.top < rect.1 - 2 || e.right > rect.2 + 2 || e.bottom > rect.3 + 2 { continue; }
            candidates.push((e.left, e.top, e.right, e.bottom));
            labels.push(e.name.clone());
            if candidates.len() >= MAX_MARKS { break; }
        }
        // Canvas / sparse-UIA fallback: when the accessibility tree yields few or no
        // markable elements (custom-drawn UIs, remote-desktop surfaces, game canvases),
        // add CPU-detected visual regions so Set-of-Marks still has candidates. The
        // extra capture+detect runs ONLY on these sparse windows, never on normal
        // apps that already expose dozens of UIA elements. Visual-only regions have
        // no accessible name (empty label); the SoM prompt leans on their position.
        const CV_AUGMENT_THRESHOLD: usize = 4;
        if candidates.len() < CV_AUGMENT_THRESHOLD {
            let cv_rect = rect;
            let extra = tokio::task::spawn_blocking(move || -> Vec<(i32, i32, i32, i32)> {
                match crate::engine::capture::capture_region_raw(Some(cv_rect)) {
                    Ok((rgba, w, h)) => {
                        let regions = ghost_ground::cv_detect::detect_regions(
                            &rgba, w, h, &ghost_ground::cv_detect::Opts::default(),
                        );
                        regions.into_iter().map(|r| (
                            cv_rect.0 + r.rect.0, cv_rect.1 + r.rect.1,
                            cv_rect.0 + r.rect.2, cv_rect.1 + r.rect.3,
                        )).collect()
                    }
                    Err(_) => Vec::new(),
                }
            }).await.unwrap_or_default();
            for abs in extra {
                if candidates.len() >= MAX_MARKS { break; }
                candidates.push(abs);
                labels.push(String::new());
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let marks: Vec<crate::engine::capture::Mark> = candidates.iter().enumerate().map(|(i, c)| {
            crate::engine::capture::Mark { label: (i + 1) as u32, x: c.0 - rect.0, y: c.1 - rect.1 }
        }).collect();
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_region_marked_jpeg(Some(rect), &marks, 1400, 82)
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
        .map_err(GhostError::Core)?;
        Ok(Some((jpeg, candidates, labels)))
    }

    /// Debug: the Set-of-Marks annotated screenshot (raw JPEG bytes) plus the
    /// numbered label list - exactly what the VLM sees when grounding by
    /// description. The fastest way to diagnose "why did grounding pick wrong".
    /// Returns (Some(jpeg) or None if nothing to mark, marks_json).
    pub async fn render_marks(&self) -> Result<(Option<Vec<u8>>, Vec<serde_json::Value>)> {
        match self.build_marks().await? {
            Some((jpeg, candidates, labels)) => {
                let marks: Vec<serde_json::Value> = labels.iter().zip(candidates.iter()).enumerate()
                    .map(|(i, (name, c))| serde_json::json!({
                        "number": i + 1, "name": name,
                        "center": {"x": (c.0 + c.2) / 2, "y": (c.1 + c.3) / 2}
                    })).collect();
                Ok((Some(jpeg), marks))
            }
            None => Ok((None, Vec::new())),
        }
    }

    async fn locate_by_description_som(&self, description: &str) -> Result<Option<(i32, i32)>> {
        let Some((jpeg, candidates, labels)) = self.build_marks().await? else {
            return Ok(None);
        };
        match crate::vision::vision_pick_mark(description, &jpeg, &labels).await? {
            Some(idx) => {
                let (l, t, r, b) = candidates[idx - 1];
                Ok(Some(((l + r) / 2, (t + b) / 2)))
            }
            None => Ok(None),
        }
    }

    /// Set-of-Marks for a NAMED window, occlusion-proof.
    ///
    /// The foreground variant above breaks exactly when the product promises
    /// most: an agent drives a background window that is COVERED, so the
    /// screen pixels inside its rect belong to whatever is on top. This
    /// variant renders the target window's own surface (PrintWindow) and marks
    /// the elements of ITS subtree - the VLM sees the intended target even
    /// when the user cannot. Returns element centres in SCREEN coordinates so
    /// downstream dispatch is unchanged.
    async fn locate_by_description_som_in_window(
        &self,
        window: &str,
        description: &str,
    ) -> Result<Option<(i32, i32, isize)>> {
        let windows_list = core_list_windows().map_err(GhostError::Core)?;
        let ql = window.to_lowercase();
        let win = windows_list.iter()
            .find(|x| x.name.to_lowercase().contains(&ql))
            .ok_or_else(|| GhostError::Vision(format!("no window matching '{window}'")))?
            .clone();
        let hwnd = win.hwnd;
        let Some((jpeg, candidates, labels)) = self.build_marks_in_hwnd(hwnd).await? else {
            return Ok(None);
        };
        match crate::vision::vision_pick_mark(description, &jpeg, &labels).await? {
            Some(idx) => {
                let (l, t, r, b) = candidates[idx - 1];
                Ok(Some(((l + r) / 2, (t + b) / 2, hwnd)))
            }
            None => Ok(None),
        }
    }

    /// [`Self::render_marks`] for window `hwnd`: its own surface and its own
    /// subtree, never the foreground window's.
    pub async fn render_marks_in(&self, hwnd: isize) -> Result<(Option<Vec<u8>>, Vec<serde_json::Value>)> {
        match self.build_marks_in_hwnd(hwnd).await? {
            Some((jpeg, candidates, labels)) => {
                let marks: Vec<serde_json::Value> = labels.iter().zip(candidates.iter()).enumerate()
                    .map(|(i, (name, c))| serde_json::json!({
                        "number": i + 1, "name": name,
                        "center": {"x": (c.0 + c.2) / 2, "y": (c.1 + c.3) / 2}
                    })).collect();
                Ok((Some(jpeg), marks))
            }
            None => Ok((None, Vec::new())),
        }
    }

    /// The Set-of-Marks image, candidate rects (screen coordinates) and labels
    /// for window `hwnd`, rendered from the window's own surface.
    async fn build_marks_in_hwnd(&self, hwnd: isize)
        -> Result<Option<(Vec<u8>, Vec<(i32, i32, i32, i32)>, Vec<String>)>> {
        let rect = crate::engine::system::window_rect(hwnd)
            .ok_or_else(|| GhostError::Vision(format!("window {hwnd:#x} has no rect")))?;
        let els = self.tree.collect_in_hwnd(hwnd, 200).map_err(GhostError::Core)?;
        const MAX_MARKS: usize = 50;
        // Named elements first: the SoM prompt leans on accessible labels for
        // disambiguation, and a raw subtree walk front-loads anonymous
        // container panes that would burn the whole mark budget.
        let mut named: Vec<(crate::engine::uia::element::BoundingRect, String)> = Vec::new();
        let mut unnamed: Vec<crate::engine::uia::element::BoundingRect> = Vec::new();
        for e in &els {
            let Some(r) = e.bounding_rect() else { continue };
            if r.right <= r.left || r.bottom <= r.top { continue; }
            let cx = (r.left + r.right) / 2;
            let cy = (r.top + r.bottom) / 2;
            if cx < rect.0 || cy < rect.1 || cx > rect.2 || cy > rect.3 { continue; }
            let n = e.name();
            if n.trim().is_empty() { unnamed.push(r); } else { named.push((r, n)); }
        }
        let mut candidates: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for (r, n) in named.into_iter().take(MAX_MARKS) {
            candidates.push((r.left, r.top, r.right, r.bottom));
            labels.push(n);
        }
        for r in unnamed.into_iter().take(MAX_MARKS.saturating_sub(candidates.len())) {
            candidates.push((r.left, r.top, r.right, r.bottom));
            labels.push(String::new());
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let marks: Vec<crate::engine::capture::Mark> = candidates.iter().enumerate().map(|(i, c)| {
            crate::engine::capture::Mark { label: (i + 1) as u32, x: c.0 - rect.0, y: c.1 - rect.1 }
        }).collect();
        // Windows renders the target's own surface via PrintWindow, so the
        // marks are correct even when the window is fully covered. Linux has
        // no occlusion-proof window capture: it grabs the screen region, which
        // is honest about needing the window visible (capability matrix).
        #[cfg(windows)]
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_window_marked_jpeg(hwnd, &marks, 1400, 82)
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
        .map_err(GhostError::Core)?;
        #[cfg(not(windows))]
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_region_marked_jpeg(Some(rect), &marks, 1400, 82)
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
        .map_err(GhostError::Core)?;
        Ok(Some((jpeg, candidates, labels)))
    }

    #[tracing::instrument(skip(self), fields(desc = %description))]
    pub async fn locate_by_description(&self, description: &str) -> Result<(i32, i32)> {
        // Prefer Set-of-Marks: pick a real detected element by number (exact rect)
        // rather than trusting the model to regress pixel coordinates.
        match self.locate_by_description_som(description).await {
            Ok(Some((sx, sy))) => {
                let obs = crate::reflection::hash_obs(description);
                self.reflection.lock().unwrap().record_success(obs, format!("som '{description}' -> ({sx},{sy})"));
                return Ok((sx, sy));
            }
            Ok(None) => { /* no marks or model picked none - fall back to coord regression */ }
            Err(e) => { tracing::warn!(error=%e, "set-of-marks grounding failed; falling back to coordinate regression"); }
        }

        let rect = self.foreground_window_rect()
            .ok_or_else(|| GhostError::Vision("no foreground window for vision crop".into()))?;
        let original = (
            (rect.2 - rect.0).max(1) as u32,
            (rect.3 - rect.1).max(1) as u32,
        );
        let max_dim = 1024u32;
        let final_size = if original.0.max(original.1) > max_dim {
            let scale = max_dim as f32 / original.0.max(original.1) as f32;
            (
                ((original.0 as f32) * scale).round().max(1.0) as u32,
                ((original.1 as f32) * scale).round().max(1.0) as u32,
            )
        } else {
            original
        };
        // Off the async worker: blocking capture must not stall the runtime.
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_screen_region(
                Some(rect),
                Some(max_dim),
                crate::engine::capture::CaptureFormat::Jpeg(80),
            )
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
        .map_err(GhostError::Core)?;

        let crop = crate::vision::Crop {
            origin: (rect.0, rect.1),
            original,
            final_size,
        };

        // Prefix the description with a reflection hint if there are recent failures.
        // This steers the VLM away from repeating the same coordinate mistake.
        let augmented_description: String;
        let effective_description = if let Some(hint) = self.reflection.lock().unwrap().failure_hint() {
            augmented_description = format!("{hint}\n\nTarget: {description}");
            &augmented_description
        } else {
            description
        };

        let coords = crate::vision::vision_locate(effective_description, &jpeg, final_size).await?;
        // HIGH-4: wire the reflection buffer so failure_hint() is not always empty.
        // RefCell borrow is safe: session runs on a single block_on thread (!Send).
        let obs = crate::reflection::hash_obs(description);
        match coords {
            Some((vx, vy)) => {
                let (sx, sy) = crop.to_screen(vx, vy);
                self.reflection.lock().unwrap().record_success(obs, format!("locate '{description}' -> ({sx},{sy})"));
                Ok((sx, sy))
            }
            None => {
                self.reflection.lock().unwrap().record_failure(obs, format!("locate '{description}'"), "not found");
                Err(GhostError::ElementNotFound {
                    query: format!("description={description}"),
                    screenshot: None,
                })
            }
        }
    }

    /// Vision fallback + click. One round-trip for "click the blue Submit button".
    /// Locate by description scoped to a named window (occlusion-proof SoM).
    /// Returns screen centre plus the window's hwnd for downstream dispatch.
    pub async fn locate_by_description_in(
        &self,
        window: &str,
        description: &str,
    ) -> Result<(i32, i32, isize)> {
        match self.locate_by_description_som_in_window(window, description).await? {
            Some(hit) => Ok(hit),
            None => Err(GhostError::ElementNotFound {
                query: format!("description '{description}' in window '{window}'"),
                screenshot: None,
            }),
        }
    }

    pub async fn click_by_description(&self, description: &str) -> Result<()> {
        self.click_by_description_in(None, description).await
    }

    /// Click by natural-language description, optionally scoped to a named
    /// window. With `window`, grounding uses that window's OWN rendered surface
    /// (occlusion-proof) and the click is posted to it - no focus, no cursor.
    pub async fn click_by_description_in(
        &self,
        window: Option<&str>,
        description: &str,
    ) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        if let Some(w) = window {
            let (x, y, hwnd) = match self.locate_by_description_som_in_window(w, description).await? {
                Some(hit) => hit,
                None => return Err(GhostError::ElementNotFound {
                    query: format!("description '{description}' in window '{w}'"),
                    screenshot: None,
                }),
            };
            if self.is_background_only() {
                self.click_at_background(x, y, Some(hwnd), None).await?;
            } else {
                self.click_at(x, y).await?;
            }
            return Ok(());
        }
        let (x, y) = self.locate_by_description(description).await?;
        // Under the enforced background policy the grounded point is posted to
        // the window that owns it (with UIA Invoke fallback) instead of moving
        // the real cursor - same dispatch every other anchored verb uses.
        if self.is_background_only() {
            self.click_at_background(x, y, None, None).await?;
            return Ok(());
        }
        self.click_at(x, y).await
    }

    /// Vision fallback + click + type. For form fills where UIA name is unstable.
    pub async fn type_by_description(&self, description: &str, text: &str) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        let (x, y) = self.locate_by_description(description).await?;
        self.click_at(x, y).await?;
        crate::engine::input::keyboard::type_text(text).map_err(GhostError::Core)
    }

    /// VLM-based structured field extraction for ghost_query.
    ///
    /// Takes a foreground screenshot (or region if provided), asks the VLM to extract
    /// `fields` by name, and returns a JSON map of `{ field: value_or_null }`.
    /// Fields the VLM cannot find are returned as `null`.
    ///
    /// This is the VLM fallback tier for `handle_ghost_query`; it is called only for
    /// fields that UIA/OCR did not fill (i.e., the `unmatched` list).
    pub async fn query_extract(
        &self,
        fields: &[String],
        region: Option<(i32, i32, i32, i32)>,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        if fields.is_empty() {
            return Ok(serde_json::Map::new());
        }
        let rect = region.or_else(|| self.foreground_window_rect());
        // Off the async worker: blocking capture must not stall the runtime.
        let jpeg = tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_screen_region(
                rect,
                Some(1024),
                crate::engine::capture::CaptureFormat::Jpeg(80),
            )
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
        .map_err(GhostError::Core)?;
        crate::vision::vision_extract(fields, &jpeg).await
    }

    /// Local OCR text search via Windows.Media.Ocr (free, on-device, no API).
    /// Searches for `needle` (case-insensitive contains) in the foreground window
    /// (or full screen if `foreground=false`). Returns center pixel of first match.
    /// Faster + cheaper than locate_by_description for plain-text cases; ~50-200ms typical.
    ///
    /// The blocking WinRT spin-wait (IAsyncOperation::get) runs on a spawn_blocking
    /// thread so it does not block the async runtime.
    #[tracing::instrument(skip(self), fields(needle = %needle, foreground))]
    pub async fn find_text_local(&self, needle: &str, foreground: bool) -> Result<Option<(i32, i32)>> {
        let region = if foreground { self.foreground_window_rect() } else { None };
        let needle = needle.to_string();
        let task = tokio::task::spawn_blocking(move || {
            crate::engine::ocr::find_text_local(&needle, region).map_err(GhostError::Core)
        });
        // The WinRT OCR spin-wait has no internal timeout; bound it here so a hung
        // engine can't occupy a blocking-pool thread (and this call) forever.
        match timeout(Duration::from_millis(OCR_TIMEOUT_MS), task).await {
            Ok(joined) => joined
                .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?,
            Err(_elapsed) => Err(GhostError::Core(crate::engine::error::CoreError::JobTimeout)),
        }
    }

    // -----------------------------------------------------------------------
    // Grounding cascade (W2)
    // -----------------------------------------------------------------------

    /// Run the grounding cascade for `target`.
    ///
    /// Tier order: Cache → UIA → OCR → [YOLO (optional T4)] → VLM.
    /// T4 (YOLO) is included only when the crate is built with `--features yolo`
    /// AND `GHOST_YOLO_MODEL` env var points at a valid `.onnx` file.
    ///
    /// `mode = Instant` skips VLM; the engine auto-escalates to Deliberate on miss.
    /// `mode = Deliberate` tries VLM from the start.
    ///
    /// Returns `Grounded` (rect + center + confidence + source) on success.
    /// Updates cumulative telemetry via the session's `grounding_stats` RefCell.
    ///
    /// # COM safety
    /// Must be called on the STA thread (the tokio block_on loop). CacheTier and
    /// UiaTier touch COM directly; they never cross thread boundaries here.
    #[tracing::instrument(skip(self), fields(target = ?target, ?mode))]
    pub async fn ground(&self, target: Target, mode: LocateMode) -> Result<Grounded> {
        // Coords bypass all tiers.
        if let Target::Coords(x, y) = target {
            return Ok(Grounded::from_point((x, y), 1.0, Tier::Cache));
        }

        let hwnd = foreground_hwnd();

        // Build tiers fresh per call: lifetimes borrow from &self which is valid
        // for the entire async scope below (no Send needed, same STA thread).
        let cache = CacheTier {
            locator_cache: &self.locator_cache,
            tree: &self.tree,
            hwnd,
        };
        let uia = UiaTier::new(&self.tree, &self.locator_cache, hwnd);
        let ocr = OcrTier { session: self };
        let vlm = VlmTier { session: self };

        // T4: YOLO tier inserted between OCR and VLM only when feature is enabled
        // and the model file is present (from_env() reads GHOST_YOLO_MODEL).
        #[cfg(feature = "yolo")]
        let yolo_detector = ghost_ground::yolo::YoloDetector::from_env().ok();

        #[cfg(not(feature = "yolo"))]
        let tiers: Vec<Box<dyn ghost_ground::engine::GroundingTier + Send + Sync + '_>> = vec![
            Box::new(cache),
            Box::new(uia),
            Box::new(ocr),
            Box::new(vlm),
        ];

        #[cfg(feature = "yolo")]
        let tiers: Vec<Box<dyn ghost_ground::engine::GroundingTier + Send + Sync + '_>> = {
            let mut t: Vec<Box<dyn ghost_ground::engine::GroundingTier + Send + Sync + '_>> = vec![
                Box::new(cache),
                Box::new(uia),
                Box::new(ocr),
            ];
            if let Some(detector) = yolo_detector {
                t.push(Box::new(YoloTier { session: self, detector }));
            }
            t.push(Box::new(vlm));
            t
        };

        // Engine is local to this call — no need to store it.
        let mut engine = GroundingEngine::new(tiers);

        let result = engine.locate(&target, mode).await;

        // Merge stats into session's cumulative stats.
        {
            let call_stats = engine.stats();
            let mut sess_stats = self.grounding_stats.lock().unwrap();
            sess_stats.instant_hits += call_stats.instant_hits;
            sess_stats.deliberate_hits += call_stats.deliberate_hits;
            sess_stats.total_misses += call_stats.total_misses;
            for (tier_key, ts) in &call_stats.by_tier {
                let entry = sess_stats.by_tier
                    .entry(tier_key.clone())
                    .or_default();
                entry.attempts += ts.attempts;
                entry.hits += ts.hits;
                entry.total_ms += ts.total_ms;
            }
        }

        // Also bump cache seq so wait_until conditions on cache_seq progress.
        self.cache.bump_seq();

        result.ok_or_else(|| GhostError::ElementNotFound {
            query: format!("{target:?}"),
            screenshot: None,
        })
    }

    /// Snapshot current grounding cascade telemetry (across all `ground()` calls this session).
    pub fn grounding_stats(&self) -> GroundingStats {
        self.grounding_stats.lock().unwrap().clone()
    }

    /// Local OCR + click. Polls until needle appears or timeout. Event-driven backoff.
    pub async fn click_text_local(&self, needle: &str, timeout_ms: u64) -> Result<()> {
        let start = std::time::Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let bus = EventBus::global();
        let mut last_seq = bus.seq();
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            if let Some((x, y)) = self.find_text_local(needle, true).await? {
                return self.click_at(x, y).await;
            }
            if start.elapsed() >= deadline {
                return Err(GhostError::Timeout {
                    action: format!("click_text_local:{needle}"),
                    ms: timeout_ms,
                });
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let backoff = if elapsed_ms < 1000 { 100 }
                          else if elapsed_ms < 3000 { 200 }
                          else { 400 };
            if let Ok(s) = bus.wait_for_change(last_seq, backoff).await { last_seq = s; }
        }
    }

    /// Click at absolute pixel coordinates without finding an element.
    pub async fn click_at(&self, x: i32, y: i32) -> Result<()> {
        if is_stopped() {
            return Err(GhostError::Stopped);
        }
        crate::engine::input::mouse::click(x, y).map_err(GhostError::Core)
    }

    /// Click at screen coordinates WITHOUT taking the cursor or foreground.
    ///
    /// Posts WM_LBUTTONDOWN/UP to the window that owns the point - the same
    /// non-activating mechanism the named-element background click uses.
    /// `hwnd_override` pins the target window explicitly: coordinates come from
    /// UIA bounding rects, which are valid even when the window is OCCLUDED, but
    /// WindowFromPoint only sees the topmost window - so a chained
    /// find -> click_at flow must pass the found element's hwnd through, or the
    /// click lands in whatever covers it.
    ///
    /// Verified by an occlusion-proof PrintWindow before/after delta scoped to a
    /// small ROI around the point. When the posted messages had no pixel effect
    /// (WinUI/UWP apps route input through their pointer pipeline, not window
    /// messages), the element under the point is resolved via UIA and driven
    /// with InvokePattern instead - flagged in `note`, since Invoke may activate
    /// the window. `verified` stays null when nothing could render; never a
    /// blind success.
    #[cfg(windows)]
    pub async fn click_at_background(
        &self,
        x: i32,
        y: i32,
        hwnd_override: Option<isize>,
        target_hint: Option<isize>,
    ) -> Result<serde_json::Value> {
        if is_stopped() { return Err(GhostError::Stopped); }
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::WindowFromPoint;
        let hwnd = match hwnd_override {
            Some(h) if h != 0 => h,
            _ => {
                let at = unsafe { WindowFromPoint(POINT { x, y }).0 as isize };
                // With a resolved target (anchor or window=), the window at the
                // point must be the target's or one it owns: otherwise someone
                // else's window is lying over the target and the click would
                // land in it (see cover_allowed). With no target, the caller
                // addressed the screen itself and the point's owner is it.
                if let Some(target) = target_hint.filter(|t| *t != 0) {
                    let cover = cover_at(at, target);
                    if !cover_allowed(&cover) {
                        return Err(cover_refusal(
                            x,
                            y,
                            &window_title_of(cover.hwnd),
                            cover.pid,
                            &window_title_of(target),
                        ));
                    }
                }
                at
            }
        };
        if hwnd == 0 {
            return Err(GhostError::Vision(format!(
                "click_at background: no window at ({x},{y})"
            )));
        }
        // Post to the deepest child window under the point inside the target's
        // top-level window. Posting to the top-level window (as a pinned hwnd
        // did) never reaches a child control: every pinned click fell through
        // to UIA Invoke, 337-360 ms, and Invoke activates the window
        // (docs/benches/2026-11-25-final, e1_click_at).
        let t_start = std::time::Instant::now();
        let root = root_window(hwnd);
        let dispatch = deepest_child_at(root, x, y);
        let windowless = dispatch == root;
        let fg_before = crate::engine::system::foreground_window();
        let cur_before = crate::engine::system::cursor_pos();
        let before = crate::engine::capture::capture_window_printwindow(root).ok();
        let title_before = titles_of(root);
        let t_prepare = t_start.elapsed().as_millis() as u64;
        crate::engine::input::BackgroundClicker::click_screen(dispatch, x, y)
            .map_err(GhostError::Core)?;
        let t_posted = std::time::Instant::now();
        let (mut verified, mut verified_by) = poll_point_effect(root, &before, &title_before).await;
        let t_verify = t_posted.elapsed().as_millis() as u64;
        // UIA Invoke only when nothing posted could reach a control (windowless
        // content: WinUI, Chromium) AND nothing changed. A click posted to a
        // real child control was delivered; invoking after it pressed the
        // button a second time - 39 activations in 20 calls (stage-7 c1-before).
        // When the target window is pinned (hwnd override), hit-testing MUST
        // stay inside that window's subtree - screen-space ElementFromPoint
        // returns the TOPMOST element at the point, which for an occluded window
        // is the covering app, not the target. Walk the pinned subtree and take
        // the smallest element whose rect contains the point (deepest match).
        let mut note: Option<String> = None;
        if invoke_fallback_due(windowless, verified) {
            let hit = if hwnd_override.is_some() {
                let els = self.tree.collect_in_hwnd(root, 200).unwrap_or_default();
                let mut best: Option<crate::engine::uia::element::UiaElement> = None;
                let mut best_area = i64::MAX;
                for el in els {
                    if let Some(r) = el.bounding_rect() {
                        if x >= r.left && x <= r.right && y >= r.top && y <= r.bottom {
                            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
                            if area < best_area {
                                best_area = area;
                                best = Some(el);
                            }
                        }
                    }
                }
                best
            } else {
                self.tree.element_from_point(x, y).ok().flatten()
            };
            if let Some(el) = hit {
                match crate::engine::uia::patterns::invoke_ex(&el, false) {
                    Ok(()) => {
                        let after_post = crate::engine::capture::capture_window_printwindow(root).ok();
                        (verified, verified_by) = poll_point_effect(root, &after_post, &titles_of(root)).await;
                        note = Some("posted messages had no effect; clicked via UIA Invoke (windowless control) - the window may have activated".into());
                    }
                    Err(_) => {
                        note = Some("posted messages had no effect and the element under the point exposes no Invoke pattern - read state to confirm".into());
                    }
                }
            } else {
                note = Some("posted messages had no effect and no element resolved under the point - read state to confirm".into());
            }
        } else if verified == Some(false) {
            note = Some("click posted to the control under the point; within 80 ms neither the window title nor its pixels changed - read state to confirm".into());
        }
        let focus_preserved = fg_before == crate::engine::system::foreground_window();
        let cursor_preserved = cursor_unchanged(cur_before, crate::engine::system::cursor_pos());
        let mut out = serde_json::json!({
            "ok": true,
            "mode": "background",
            "action": "click_at",
            "x": x, "y": y,
            "verified": verified,
            "focus_preserved": focus_preserved,
            "cursor_preserved": cursor_preserved,
        });
        if let (Some(obj), Some(n)) = (out.as_object_mut(), note) {
            obj.insert("note".into(), serde_json::Value::String(n));
        }
        if let (Some(obj), Some(by)) = (out.as_object_mut(), verified_by) {
            obj.insert("verified_by".into(), serde_json::Value::String(by.as_str().into()));
        }
        if let Some(obj) = out.as_object_mut() {
            // Where the time went: hit-test + pre-click capture, the poll after
            // posting, and the whole call (which includes any fallback).
            obj.insert("timing_ms".into(), serde_json::json!({
                "prepare": t_prepare, "verify": t_verify, "total": t_start.elapsed().as_millis() as u64,
            }));
        }
        Ok(out)
    }

    /// Posted-message coordinate clicks are a Win32 mechanism (WM_LBUTTONDOWN
    /// to the window owning the point); other platforms report the gap instead
    /// of faking it, consistent with the capability matrix.
    #[cfg(not(windows))]
    pub async fn click_at_background(
        &self,
        _x: i32,
        _y: i32,
        _hwnd_override: Option<isize>,
        _target_hint: Option<isize>,
    ) -> Result<serde_json::Value> {
        Err(GhostError::Vision(
            "click_at background is Windows-only (posted WM_LBUTTONDOWN); use the foreground path on this platform".into(),
        ))
    }

    /// Capture the primary monitor as PNG bytes.
    /// HIGH-2: runs on a spawn_blocking thread so the DXGI wait (up to 50ms) never
    /// blocks a tokio worker. D3D11/DXGI objects are MTA-safe behind the global Mutex.
    pub async fn screenshot(&self, _region: Region) -> Result<Vec<u8>> {
        tokio::task::spawn_blocking(|| capture_screen().map_err(GhostError::Core))
            .await
            .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
    }

    /// Capture a screen region with optional downscale and JPEG/PNG encoding.
    /// rect: (left, top, right, bottom) in pixels; None = full screen.
    /// max_dim: longest-edge size after downscale; None = no downscale.
    /// jpeg_quality: 0-100; None = PNG output.
    /// For vision payloads, prefer rect=focused_window_bbox(), max_dim=Some(768), jpeg_quality=Some(75).
    /// HIGH-2: runs on a spawn_blocking thread for the same reason as screenshot().
    #[tracing::instrument(skip(self), fields(rect = ?rect, max_dim, jpeg_quality))]
    pub async fn screenshot_region(
        &self,
        rect: Option<(i32, i32, i32, i32)>,
        max_dim: Option<u32>,
        jpeg_quality: Option<u8>,
    ) -> Result<Vec<u8>> {
        let format = match jpeg_quality {
            Some(q) => crate::engine::capture::CaptureFormat::Jpeg(q),
            None => crate::engine::capture::CaptureFormat::Png,
        };
        tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_screen_region(rect, max_dim, format).map_err(GhostError::Core)
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
    }

    /// Screenshot of ONE window by handle (PrintWindow: works while covered),
    /// optionally cropped to a screen-space rect inside it.
    pub async fn screenshot_window(
        &self,
        hwnd: isize,
        crop: Option<(i32, i32, i32, i32)>,
        max_dim: Option<u32>,
        jpeg_quality: Option<u8>,
    ) -> Result<Vec<u8>> {
        let format = match jpeg_quality {
            Some(q) => crate::engine::capture::CaptureFormat::Jpeg(q),
            None => crate::engine::capture::CaptureFormat::Png,
        };
        tokio::task::spawn_blocking(move || {
            crate::engine::capture::capture_window_encoded(hwnd, crop, max_dim, format)
                .map_err(GhostError::Core)
        })
        .await
        .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
    }

    /// OCR one window by handle (works while covered) for `needle`.
    pub async fn find_text_in_window(&self, needle: &str, hwnd: isize) -> Result<Option<(i32, i32)>> {
        let needle = needle.to_string();
        let task = tokio::task::spawn_blocking(move || {
            crate::engine::ocr::find_text_in_window(&needle, hwnd).map_err(GhostError::Core)
        });
        match timeout(Duration::from_millis(OCR_TIMEOUT_MS), task).await {
            Ok(joined) => joined
                .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?,
            Err(_elapsed) => Err(GhostError::Core(crate::engine::error::CoreError::JobTimeout)),
        }
    }

    /// Bounding rect of the foreground window: (left, top, right, bottom) or None if no window focused.
    /// Useful as the rect arg to screenshot_region for tight vision crops.
    pub fn foreground_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        crate::engine::system::foreground_window_rect()
    }

    /// Launch a process by name or path. Returns PID.
    pub async fn launch(&self, exe: &str) -> Result<u32> {
        crate::error::ensure_not_stopped()?;
        crate::shell::ensure_launch_allowed(exe)?;
        proc_launch(exe).map_err(GhostError::Core)
    }

    /// Trigger emergency stop: halts all automation, releases modifier keys.
    pub fn stop(&self) {
        crate::engine::input::hotkey::trigger_stop();
        crate::engine::input::hotkey::release_all_modifiers();
    }

    /// An agent's reset (`ghost_reset`): lifts a stop raised with `ghost_stop`.
    /// A stop the human raised (Ctrl+Alt+G) is refused with
    /// `GhostError::HumanStopped`, which names the human's ways out; even if
    /// the human presses while this runs, `reset_stop` never lowers their mark.
    /// When the shared stop event cannot be read, nothing can be lifted (the
    /// process fails closed): say so rather than answer ok.
    pub fn reset(&self) -> Result<()> {
        if crate::error::stop_event_error().is_some() {
            return Err(GhostError::Stopped);
        }
        if crate::error::human_stop_active() {
            return Err(GhostError::HumanStopped);
        }
        reset_stop();
        Ok(())
    }

    /// The human's resume (`ghost reset` in a terminal; Ctrl+Alt+Shift+G does
    /// the same from the hotkey thread): lifts any stop, theirs included.
    pub fn reset_human(&self) {
        crate::engine::input::hotkey::reset_human_stop();
    }

    /// Press and release a named key: Enter, Tab, Escape, F5, ArrowUp, Ctrl, etc.
    /// A single character with no VK mapping (an operator/punctuation symbol like
    /// `*`, `/`, `-`, `.`, `=`) is sent as a Unicode character - layout-independent
    /// and exactly the intended glyph - instead of failing. Multi-char unknown
    /// names still error.
    pub async fn press(&self, key: &str) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        if let Some(vk) = name_to_vk(key) {
            return press_key(vk).map_err(GhostError::Core);
        }
        if key.chars().count() == 1 {
            return crate::engine::input::keyboard::type_text(key).map_err(GhostError::Core);
        }
        Err(GhostError::Core(crate::engine::error::CoreError::Win32 {
            code: 0, context: "unknown key name",
        }))
    }

    /// Press a modifier+key combo: modifiers=["Ctrl"], key="c" for Ctrl+C.
    pub async fn hotkey(&self, modifiers: &[&str], key: &str) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        let mut mod_vks = Vec::new();
        for m in modifiers {
            let vk = name_to_vk(m).ok_or(GhostError::Core(
                crate::engine::error::CoreError::Win32 { code: 0, context: "unknown modifier name" }
            ))?;
            mod_vks.push(vk);
        }
        let key_vk = name_to_vk(key).ok_or(GhostError::Core(
            crate::engine::error::CoreError::Win32 { code: 0, context: "unknown key name" }
        ))?;
        // Release held modifiers on EVERY exit path so a SendInput failure can
        // never leave Ctrl/Shift/Alt stuck down (a stuck modifier corrupts all
        // later keyboard input system-wide). This must cover a failure DURING the
        // modifiers-down loop too - if key-down succeeds for Ctrl but fails for
        // Shift, the already-pressed Ctrl must still be released before returning.
        let mut pressed = Vec::new();
        let down_result: Result<()> = (|| {
            for vk in &mod_vks {
                core_key_down(*vk).map_err(GhostError::Core)?;
                pressed.push(*vk);
            }
            Ok(())
        })();
        if let Err(e) = down_result {
            for vk in pressed.iter().rev() {
                let _ = core_key_up(*vk);
            }
            return Err(e);
        }
        let result = press_key(key_vk).map_err(GhostError::Core);
        for vk in pressed.iter().rev() {
            let _ = core_key_up(*vk);
        }
        result
    }

    /// Hold a key down without releasing.
    pub async fn key_down(&self, key: &str) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        let vk = name_to_vk(key).ok_or(GhostError::Core(
            crate::engine::error::CoreError::Win32 { code: 0, context: "unknown key name" }
        ))?;
        core_key_down(vk).map_err(GhostError::Core)
    }

    /// Release a key held by key_down. Allowed while stopped: a stop releases
    /// only the modifiers, and a key left down is worse than one released.
    pub async fn key_up(&self, key: &str) -> Result<()> {
        let vk = name_to_vk(key).ok_or(GhostError::Core(
            crate::engine::error::CoreError::Win32 { code: 0, context: "unknown key name" }
        ))?;
        core_key_up(vk).map_err(GhostError::Core)
    }

    /// Move mouse without clicking. Triggers hover states, dropdown menus, tooltips.
    pub async fn hover(&self, x: i32, y: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        core_hover(x, y).map_err(GhostError::Core)
    }

    /// Right-click at pixel coordinates.
    pub async fn right_click_at(&self, x: i32, y: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        core_right_click(x, y).map_err(GhostError::Core)
    }

    /// Double-click at pixel coordinates.
    pub async fn double_click_at(&self, x: i32, y: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        core_double_click(x, y).map_err(GhostError::Core)
    }

    /// Drag from one position to another.
    pub async fn drag(&self, from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        core_drag(from_x, from_y, to_x, to_y).map_err(GhostError::Core)
    }

    /// Scroll at coordinates. direction: "up"/"down"/"left"/"right". amount = wheel notches.
    pub async fn scroll(&self, x: i32, y: i32, direction: &str, amount: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        core_scroll(x, y, direction, amount).map_err(GhostError::Core)
    }

    /// Read the current clipboard text. Returns empty string if clipboard is empty.
    pub async fn get_clipboard(&self) -> Result<String> {
        core_get_clipboard().map_err(GhostError::Core)
    }

    /// Write text to the clipboard.
    pub async fn set_clipboard(&self, text: &str) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        core_set_clipboard(text).map_err(GhostError::Core)
    }

    /// Enter `text` by pasting: save the current clipboard, set it to `text`,
    /// send paste (Cmd+V on macOS, Ctrl+V elsewhere), then restore the original clipboard. This is the reliable
    /// path for rich-text web editors (Monaco, ProseMirror, Slate) that ignore
    /// both ValuePattern.SetValue and synthesized per-char keystrokes but DO
    /// honor a real paste. The clipboard is always restored: on error, and when
    /// the call is aborted mid-paste (see `paste_via_clipboard`). The restore
    /// is not refused by a stop that landed mid-paste. Ctrl is released inside
    /// `hotkey`, which has no await between press and release.
    pub async fn paste_text(&self, text: &str) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        paste_via_clipboard(
            text,
            // Best-effort save of the existing clipboard (may be empty/non-text).
            || core_get_clipboard().ok(),
            |t| core_set_clipboard(t).map_err(GhostError::Core),
            |prev| {
                let _ = core_restore_clipboard(prev);
            },
            self.hotkey(&[SHORTCUT_MODIFIER], "v"),
        )
        .await
    }

    /// Bring the window whose title contains `name` to the foreground and confirm it,
    /// restoring it first if minimized. Errors loudly on failure - callers use this
    /// to guarantee keyboard input lands in the intended window.
    pub async fn ensure_window_foreground(&self, name: &str) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        let n = name.to_string();
        tokio::task::spawn_blocking(move || core_focus_window(&n))
            .await
            .map_err(|e| GhostError::Core(crate::engine::error::CoreError::WorkerPanic(e.to_string())))?
            .map_err(GhostError::Core)
    }

    /// True when the process focus policy forbids touching the real cursor /
    /// foreground window (the default). Callers use this to route window-anchored
    /// find/act to the background machinery instead of demanding focus.
    /// The policy machinery is Windows-only; other platforms have no enforced
    /// background mode yet, so nothing needs rerouting there.
    #[cfg(windows)]
    pub fn is_background_only(&self) -> bool {
        crate::engine::focus::is_background_only()
    }

    #[cfg(not(windows))]
    pub fn is_background_only(&self) -> bool {
        false
    }

    /// Resolve an element inside a named window WITHOUT focusing anything.
    ///
    /// The background counterpart of a grounded `find`: under the default
    /// `background` policy an anchored lookup must scope to the target window's
    /// UIA subtree rather than demand foreground - raising the window is exactly
    /// what the policy exists to refuse. Returns the same shape the grounding
    /// cascade reports (centre, rect, source), so MCP responses stay uniform.
    pub async fn find_background(&self, window: &str, by: By, index: Option<usize>) -> Result<serde_json::Value> {
        if is_stopped() { return Err(GhostError::Stopped); }
        // A just-launched app may not appear in the window list for a few hundred
        // milliseconds. Poll briefly instead of failing on the first enumeration -
        // an anchored lookup that races a launch should wait, not error.
        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        let win = loop {
            let windows_list = core_list_windows().map_err(GhostError::Core)?;
            let ql = window.to_lowercase();
            let found = windows_list.iter()
                .find(|x| x.name.to_lowercase().contains(&ql))
                .cloned();
            if let Some(w) = found {
                break w;
            }
            if std::time::Instant::now() >= deadline {
                return Err(GhostError::Vision(format!(
                    "no window matching '{window}'"
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Description targets need vision grounding (a network VLM round trip on
        // pixels) - not available without a screen-facing path; say so plainly.
        if matches!(by, By::Description(_)) {
            return Err(GhostError::Vision(format!(
                "description targets need vision grounding; desc={}",
                match &by { By::Description(d) => d.as_str(), _ => "" }
            )));
        }
        let (name_filter, role_filter): (Option<&str>, Option<&str>) = match &by {
            By::Name(n) => (Some(n), None),
            By::Role(r) => (None, Some(r)),
            _ => (None, None),
        };
        // Walk the window's subtree once. The cap bounds the walk, not the
        // reported count - `matches` must reflect every hit so index
        // disambiguation is honest about how many there are. A just-launched
        // app's UIA tree also populates asynchronously, so retry briefly on
        // zero matches before declaring the element absent.
        let cap = index.map_or(10, |i| (i + 1).max(50));
        let name_filter = name_filter.map(|s| s.to_string());
        let role_filter = role_filter.map(|s| s.to_string());
        let el_deadline = std::time::Instant::now() + Duration::from_millis(1500);
        let matches = loop {
            let m = self.tree
                .find_all_in_hwnd(win.hwnd, name_filter.as_deref(), role_filter.as_deref(), cap)
                .map_err(GhostError::Core)?;
            if !m.is_empty() || std::time::Instant::now() >= el_deadline {
                break m;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let total = matches.len();
        let el = match index {
            Some(i) => matches.get(i).ok_or_else(|| GhostError::ElementNotFound {
                query: format!("{by:?} index {i} in window '{window}' (found {total} matches)"),
                screenshot: None,
            })?,
            None => matches.first().ok_or_else(|| GhostError::ElementNotFound {
                query: format!("{by:?} in window '{window}'"),
                screenshot: None,
            })?,
        };
        let name = el.name();
        let rect = el.bounding_rect().map(|r| (r.left, r.top, r.right, r.bottom));
        let (center, rect4) = match rect {
            Some((l, t, r, b)) => (((l + r) / 2, (t + b) / 2), (l, t, r, b)),
            None => ((0, 0), (0, 0, 0, 0)),
        };
        Ok(serde_json::json!({
            "center": { "x": center.0, "y": center.1 },
            "rect": { "left": rect4.0, "top": rect4.1, "right": rect4.2, "bottom": rect4.3 },
            "source": "uia",
            "confidence": 1.0,
            "dispatch_mode": "background",
            "name": name,
            "has_rect": rect.is_some(),
            "escalated": false,
            "matches": total,
            "index": index,
            "window": win.name,
            "hwnd": win.hwnd,
        }))
    }

    /// List all visible top-level windows.
    pub async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        core_list_windows().map_err(GhostError::Core)
    }

    /// Windows that have vanished: not visible, not minimised, but real titled
    /// application windows. `ghost_window op=state state=restore` shows one
    /// again without activating it.
    pub async fn list_hidden_windows(&self) -> Result<Vec<WindowInfo>> {
        crate::engine::uia::tree::list_hidden_windows().map_err(GhostError::Core)
    }

    /// Bring a window to the foreground by partial name match.
    pub async fn focus_window(&self, name: &str) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        core_focus_window(name).map_err(GhostError::Core)
    }

    /// Change window state: "maximize", "minimize", "restore", or "close".
    pub async fn window_state(&self, name: &str, state: &str) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        let ws = WindowState::from_str(state).ok_or(GhostError::Core(
            crate::engine::error::CoreError::Win32 { code: 0, context: "invalid window state" }
        ))?;
        match set_window_state(name, ws) {
            Ok(()) => Ok(()),
            Err(e) => {
                // A window on one of Ghost's own hidden desktops is in neither
                // the user-desktop list nor the hidden-window list, so the name
                // lookup above cannot see it: `op=launch` could put an app on a
                // hidden desktop and `op=state state=close` could not close it.
                // The target resolver knows those windows; use the handle it
                // resolves, but only when the title really matches the name the
                // caller gave (never the session anchor by accident).
                let want = name.to_lowercase();
                if let Ok(t) = self.resolve_target(Some(name)).await {
                    if t.hwnd != 0 && t.title.to_lowercase().contains(&want) {
                        return crate::engine::uia::tree::set_window_state_hwnd(t.hwnd, ws)
                            .map_err(GhostError::Core);
                    }
                }
                Err(GhostError::Core(e))
            }
        }
    }

    /// Wait N milliseconds. Polls the emergency-stop flag so ghost_stop (or
    /// Ctrl+Alt+G) can interrupt a long sleep; returns false if interrupted.
    pub async fn wait(&self, ms: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        loop {
            if is_stopped() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return true;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
        }
    }

    /// Current event-bus sequence. Increments on each system foreground change.
    /// Pair with wait_for_event for race-free event-driven waits.
    pub fn event_seq(&self) -> u64 {
        EventBus::global().seq()
    }

    /// Wait for the next system event (foreground change) or timeout.
    /// Returns Ok(new_seq) on event, Err(Timeout) on no-event-within-deadline.
    /// Use `since_seq = event_seq()` taken before triggering the action you're awaiting.
    #[tracing::instrument(skip(self), fields(since_seq, timeout_ms))]
    pub async fn wait_for_event(&self, since_seq: u64, timeout_ms: u64) -> Result<u64> {
        EventBus::global()
            .wait_for_change(since_seq, timeout_ms)
            .await
            .map_err(|_| GhostError::Timeout {
                action: "wait_for_event".into(),
                ms: timeout_ms,
            })
    }

    /// Return structured list of interactive elements. window: optional partial window title to scope.
    pub async fn describe_screen(&self, window: Option<&str>) -> Result<Vec<crate::engine::uia::ElementDescriptor>> {
        self.tree.describe_screen(window).map_err(GhostError::Core)
    }

    /// `ghost_see mode=delta`: walk the window the target resolver chose (as
    /// `describe_window` does) and answer what changed since this window was
    /// last read - see `crate::see_delta`. Snapshots are kept per window,
    /// keyed by the resolved handle, or by the title when there is none.
    pub async fn see_delta(
        &self,
        window: Option<&str>,
        hwnd_hint: Option<isize>,
        since_seq: Option<u64>,
    ) -> Result<serde_json::Value> {
        let elements = self.describe_window(window, hwnd_hint).await?;
        // The fields and the offscreen filter of a full-mode reply, plus
        // `enabled`, so a control greying out shows as `updated`.
        let now: Vec<serde_json::Value> = elements
            .iter()
            .filter(|e| e.right > e.left && e.bottom > e.top && e.left > -30000 && e.top > -30000)
            .map(|e| serde_json::json!({
                "name": e.name, "role": e.role,
                "left": e.left, "top": e.top, "right": e.right, "bottom": e.bottom,
                "enabled": e.enabled,
            }))
            .collect();
        let key = match (hwnd_hint, window) {
            (Some(h), _) => format!("hwnd:{h}"),
            (None, Some(w)) => format!("title:{w}"),
            (None, None) => "foreground".to_string(),
        };
        let mut store = crate::see_delta::store().lock().unwrap_or_else(|p| p.into_inner());
        Ok(store.observe(&key, since_seq, now))
    }

    /// `describe_screen` for the window the target resolver chose: with its
    /// handle (`hwnd_hint`) that window is walked, not the first window whose
    /// title contains `window` - which returned a decoy's elements while the
    /// response named the target (C9b, docs/benches/2026-11-26-stage-7).
    pub async fn describe_window(
        &self,
        window: Option<&str>,
        hwnd_hint: Option<isize>,
    ) -> Result<Vec<crate::engine::uia::ElementDescriptor>> {
        match read_scope(window, hwnd_hint, cfg!(windows)) {
            #[cfg(windows)]
            ReadScope::Handle(h) => {
                if crate::engine::system::window_rect(h).is_none() {
                    return Err(GhostError::ProcessNotFound {
                        name: format!(
                            "the window resolved for '{}' (ghost_see: it has closed; nothing was read)",
                            window.unwrap_or("the anchor")
                        ),
                    });
                }
                self.tree.describe_hwnd(h).map_err(GhostError::Core)
            }
            #[cfg(not(windows))]
            ReadScope::Handle(_) => unreachable!("read_scope never picks a handle off Windows"),
            ReadScope::Title(w) => self.tree.describe_screen(Some(w)).map_err(GhostError::Core),
            ReadScope::Foreground => self.tree.describe_screen(None).map_err(GhostError::Core),
        }
    }

    /// Fast describe scoped to the foreground window subtree only.
    /// 5-50x faster than describe_screen(None); preferred default for agent loops.
    #[tracing::instrument(skip(self))]
    pub async fn describe_screen_fast(&self) -> Result<Vec<crate::engine::uia::ElementDescriptor>> {
        self.tree.describe_screen_fast().map_err(GhostError::Core)
    }

    /// Get the text value of a found element.
    pub async fn get_text(&self, by: By) -> Result<String> {
        let el = self.find(by).await?;
        Ok(el.get_text())
    }

    /// Read the current text selection of an element (TextPattern), without
    /// clobbering the clipboard. Empty string if nothing selected/unsupported.
    pub async fn get_selected_text(&self, by: By) -> Result<String> {
        let el = self.find(by).await?;
        Ok(el.get_selection())
    }

    /// [`Self::get_selected_text`] confined to window `hwnd`: a same-named
    /// element in the human's foreground window is never read.
    pub async fn get_selected_text_in(&self, hwnd: isize, by: By) -> Result<String> {
        let el = self
            .find_in_hwnd(hwnd, &by, "selection")?
            .ok_or_else(|| GhostError::ElementNotFound {
                query: format!("{by:?} in window {hwnd:#x}"),
                screenshot: None,
            })?;
        Ok(crate::GhostElement::new(el).get_selection())
    }

    /// Scroll `direction` in steps of `amount` notches at the foreground window
    /// center until an element matching `by` (name/role) becomes visible, or
    /// `max_scrolls` is reached. Returns true if the element appeared. The
    /// "scroll a long/virtualized list until X shows" primitive that linear
    /// ghost_run steps can't express.
    pub async fn scroll_until(&self, by: By, direction: &str, amount: i32, max_scrolls: u32) -> Result<bool> {
        // Center of the foreground window to aim the wheel at.
        let (cx, cy) = match self.foreground_window_rect() {
            Some((l, t, r, b)) => ((l + r) / 2, (t + b) / 2),
            None => return Err(GhostError::Vision("scroll_until: no foreground window".into())),
        };
        for _ in 0..=max_scrolls {
            if is_stopped() { return Err(GhostError::Stopped); }
            let found = match &by {
                By::Name(n) => self.tree.find_by_name_fast(n).map_err(GhostError::Core)?,
                By::Role(r) => self.tree.find_by_role_fast(r).map_err(GhostError::Core)?,
                By::Description(_) => return Err(GhostError::Vision(
                    "scroll_until supports name or role, not description".into())),
            };
            // Visible = found AND on-screen (not just present but scrolled off).
            if let Some(el) = found {
                if !el.is_offscreen() {
                    return Ok(true);
                }
            }
            self.scroll(cx, cy, direction, amount).await?;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        Ok(false)
    }

    /// Focus a browser window, type a URL into the address bar, press Enter, then wait for idle.
    pub async fn navigate_and_wait(
        &self,
        window_name: &str,
        url: &str,
        idle_timeout_ms: u64,
    ) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        // Tolerate transient FocusFailed - the navigation action itself will surface a real
        // error if the window is truly unreachable. Other errors (ProcessNotFound, etc.) still propagate.
        if let Err(e) = self.focus_window(window_name).await {
            match e {
                GhostError::Core(crate::engine::error::CoreError::FocusFailed { .. }) => {
                    tracing::warn!("focus not confirmed for '{}', proceeding", window_name);
                }
                other => return Err(other),
            }
        }
        // Ctrl+L (Cmd+L on macOS) focuses the address bar in Edge/Chrome/Firefox/Safari.
        self.hotkey(&[SHORTCUT_MODIFIER], "l").await?;
        crate::engine::input::keyboard::type_text(url).map_err(GhostError::Core)?;
        self.press("Enter").await?;
        self.wait_for_idle(Some(window_name), 3, idle_timeout_ms).await
    }

    /// Wait until `target`'s window title differs from the one it had when the
    /// target was resolved, polling every 50 ms across both surfaces. Chromium
    /// and Firefox retitle the window when a new document commits, so this is
    /// the cheapest "the navigation happened" signal that needs no DevTools
    /// port. Returns `(changed, title_now)`; a window that disappears is an
    /// error, a title that never changes is `(false, same title)`.
    pub async fn wait_for_title_change(
        &self,
        target: &crate::target::WindowTarget,
        timeout_ms: u64,
    ) -> Result<(bool, String)> {
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            let now = self
                .candidates()
                .await?
                .into_iter()
                .find(|c| c.hwnd == target.hwnd && c.surface == target.surface)
                .map(|c| c.title);
            match now {
                Some(t) if t != target.title => return Ok((true, t)),
                Some(_) => {}
                None => {
                    return Err(GhostError::ProcessNotFound {
                        name: format!("window '{}' closed during navigation", target.title),
                    })
                }
            }
            if std::time::Instant::now() >= deadline {
                return Ok((false, target.title.clone()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Snapshot for `foreground_guard_end`: the window the human has right now.
    pub fn foreground_guard_begin(&self) -> isize {
        crate::engine::system::foreground_window()
    }

    /// The background promise, enforced after the fact.
    ///
    /// Chromium activates its own window when a UIA action lands on one of its
    /// windowless controls: a ValuePattern.SetValue on a web input or on the
    /// address bar pulls the browser to the front whenever that process is
    /// allowed to take the foreground, which it is right after the human used
    /// it (measured 2026-09-05: the activation lands ~90 ms after SetValue,
    /// before any fallback runs). Nothing outside the browser can prevent
    /// that call, so it is undone: when `target_hwnd` holds the foreground
    /// after a verb and the human had a different window before it, that
    /// window is handed the foreground back through the attached-input path,
    /// and the response reports `focus_guard`. `None` means nothing was taken.
    pub async fn foreground_guard_end(
        &self,
        target_hwnd: isize,
        target_pid: u32,
        fg_before: isize,
    ) -> Option<serde_json::Value> {
        self.foreground_guard_end_within(target_hwnd, target_pid, fg_before, 0, 0).await
    }

    /// `foreground_guard_end` that keeps watching for `settle_ms`. A UIA call
    /// activates synchronously, but a POSTED click or key is handled by the
    /// target's own thread a few milliseconds after the verb has returned, so
    /// the posting paths pass a short settle window and are checked until it
    /// closes; the first observation of the theft ends the wait.
    ///
    /// "Taken" means the foreground moved to the target window OR to any other
    /// window of the target's process: a browser's bubbles and menus are
    /// separate top-level windows. The foreground goes back to `fg_before`,
    /// unless that was itself one of the target's windows (a popup the browser
    /// had raised a moment earlier) or cannot take it, in which case
    /// `fallback_fg` - the last window the human chose, per the interference
    /// audit - is used when the caller has one.
    pub async fn foreground_guard_end_within(
        &self,
        target_hwnd: isize,
        target_pid: u32,
        fg_before: isize,
        fallback_fg: isize,
        settle_ms: u64,
    ) -> Option<serde_json::Value> {
        if target_hwnd == 0 || fg_before == 0 || fg_before == target_hwnd {
            return None;
        }
        // Its own task: an abort of the call (deadline, notifications/cancelled)
        // landing at one of the awaits below must not leave the human's
        // foreground with the target.
        run_to_completion(Self::foreground_hand_back(target_hwnd, target_pid, fg_before, fallback_fg, settle_ms))
            .await
            .flatten()
    }

    async fn foreground_hand_back(
        target_hwnd: isize,
        target_pid: u32,
        fg_before: isize,
        fallback_fg: isize,
        settle_ms: u64,
    ) -> Option<serde_json::Value> {
        let is_targets = |h: isize| {
            h != 0 && (h == target_hwnd || (target_pid != 0 && crate::engine::system::window_pid(h) == target_pid))
        };
        let taken_by = wait_for_theft(fg_before, settle_ms, is_targets, crate::engine::system::foreground_window).await?;
        let started = std::time::Instant::now();
        // Where the foreground belongs: the window the human had, unless that
        // was already one of the target's own popups.
        let mut dest = fg_before;
        if is_targets(fg_before) && fallback_fg != 0 && !is_targets(fallback_fg) {
            dest = fallback_fg;
        }
        let mut restored = crate::engine::uia::tree::ensure_foreground(dest, 250).unwrap_or(false);
        if !restored {
            // The attached-input hand-back can lose a race with the target's
            // own activation; one more try after it has settled.
            tokio::time::sleep(Duration::from_millis(40)).await;
            restored = crate::engine::uia::tree::ensure_foreground(dest, 250).unwrap_or(false);
        }
        if !restored && fallback_fg != 0 && fallback_fg != dest && !is_targets(fallback_fg) {
            dest = fallback_fg;
            restored = crate::engine::uia::tree::ensure_foreground(dest, 250).unwrap_or(false);
        }
        // The hand-back must never leave the human's window hidden.
        let _ = crate::engine::uia::tree::restore_if_hidden(dest);
        let title = core_list_windows()
            .ok()
            .and_then(|l| l.into_iter().find(|w| w.hwnd == dest).map(|w| w.name))
            .unwrap_or_default();
        Some(serde_json::json!({
            "taken_by_target": true,
            "taken_by": taken_by,
            "restored": restored,
            "restored_to": { "hwnd": dest, "title": title },
            "ms": started.elapsed().as_millis() as u64,
            "note": if restored {
                "the target activated itself on the UIA action; the foreground was handed back to the window you had"
            } else {
                "the target activated itself on the UIA action and the hand-back did not confirm within 250 ms"
            },
        }))
    }

    /// Name/role lookup inside window `hwnd` only. A window that has gone is an
    /// error, never a fallback to the foreground or the desktop.
    fn find_in_hwnd(&self, hwnd: isize, by: &By, what: &str) -> Result<Option<crate::engine::uia::element::UiaElement>> {
        match by {
            By::Name(n) => self.tree.find_by_name_in_hwnd(hwnd, n).map_err(GhostError::Core),
            By::Role(r) => self.tree.find_by_role_in_hwnd(hwnd, r).map_err(GhostError::Core),
            By::Description(_) => Err(GhostError::Vision(format!("{what} supports name or role, not description"))),
        }
    }

    /// Click an element in window `hwnd`, then wait for `expected_text` to
    /// appear (or disappear) in that same window. Both searches are scoped to
    /// `hwnd`: a same-named button in the human's window is never clicked.
    #[tracing::instrument(skip(self), fields(text = %expected_text, appears, timeout_ms))]
    pub async fn click_and_wait_for_text(
        &self,
        hwnd: isize,
        target: By,
        expected_text: &str,
        appears: bool,
        timeout_ms: u64,
    ) -> Result<()> {
        let el = self
            .find_in_hwnd(hwnd, &target, "wait_for_text")?
            .ok_or_else(|| GhostError::ElementNotFound {
                query: format!("{target:?} in window {hwnd:#x}"),
                screenshot: None,
            })?;
        crate::GhostElement::new(el).click()?;
        let start = std::time::Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let bus = EventBus::global();
        let mut last_seq = bus.seq();
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            let probe = match self.tree.find_by_name_in_hwnd(hwnd, expected_text) {
                Ok(p) => p,
                // Clicking Save in a dialog that then closes: the scoped lookup
                // fails because the window is gone, and for appears=false that
                // is the wait succeeding (as in wait_for_element).
                Err(_) if closed_window_is_vanished(appears, window_gone(hwnd)) => return Ok(()),
                Err(e) => return Err(GhostError::Core(e)),
            };
            let found = probe.is_some();
            if found == appears {
                tracing::debug!(elapsed_ms = start.elapsed().as_millis() as u64, "wait_for_text hit");
                return Ok(());
            }
            if start.elapsed() >= deadline {
                return Err(GhostError::Timeout {
                    action: format!("wait_for_text:{expected_text}"),
                    ms: timeout_ms,
                });
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let backoff = if elapsed_ms < 500 { 25 }
                          else if elapsed_ms < 2000 { 75 }
                          else { 150 };
            if let Ok(s) = bus.wait_for_change(last_seq, backoff).await { last_seq = s; }
        }
    }

    /// Wait until an element matching `by` (name or role) appears (`appears=true`)
    /// or disappears (`appears=false`) in window `hwnd`, WITHOUT clicking
    /// anything first. The common "wait until the Save button exists" primitive.
    /// Scoped to `hwnd`: the same name elsewhere on the desktop neither satisfies
    /// nor blocks it, and a closed window is an error, not "disappeared".
    /// Event-bus-driven backoff, same schedule as click_and_wait_for_text.
    #[tracing::instrument(skip(self), fields(?by, appears, timeout_ms))]
    pub async fn wait_for_element(&self, hwnd: isize, by: By, appears: bool, timeout_ms: u64) -> Result<()> {
        let start = std::time::Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let bus = EventBus::global();
        let mut last_seq = bus.seq();
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            let probe = match self.find_in_hwnd(hwnd, &by, "wait_for_element") {
                Ok(p) => p,
                // The scoped lookup fails once the window itself is gone. For
                // appears=false (a "Saving..." dialog going away) that is the
                // wait succeeding, not an error.
                Err(_) if closed_window_is_vanished(appears, window_gone(hwnd)) => return Ok(()),
                Err(e) => return Err(e),
            };
            if probe.is_some() == appears {
                return Ok(());
            }
            if start.elapsed() >= deadline {
                return Err(GhostError::Timeout {
                    action: format!("wait_for_element:{by:?}:appears={appears}"),
                    ms: timeout_ms,
                });
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let backoff = if elapsed_ms < 500 { 25 } else if elapsed_ms < 2000 { 75 } else { 150 };
            if let Ok(s) = bus.wait_for_change(last_seq, backoff).await {
                last_seq = s;
            }
        }
    }

    /// Wait until an element's VALUE (ValuePattern, else the control's window
    /// text; never its name - see `typed_value`) satisfies a predicate.
    /// `pred`: "equals" | "contains" | "changes" (changes = differs from the initial
    /// value observed at call start). Returns the final value on success. Polls with
    /// the same event-bus backoff as wait_for_element. The "wait until this field
    /// fills / the total updates / autofill lands" primitive.
    /// Scoped to window `hwnd`, like wait_for_element.
    /// A name lookup reads the field, not its label: see `value_target`.
    pub async fn wait_for_value(
        &self,
        hwnd: isize,
        by: By,
        role_filter: Option<&str>,
        pred: &str,
        expected: &str,
        timeout_ms: u64,
    ) -> Result<String> {
        let start = std::time::Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let bus = EventBus::global();
        let mut last_seq = bus.seq();
        let read = |by: &By| -> Result<String> {
            Ok(crate::value_target::find_value_element(&self.tree, hwnd, by, role_filter)?
                .map(|el| crate::element::read_value(&el))
                .unwrap_or_default())
        };
        // Baseline for "changes".
        let initial = read(&by)?;
        loop {
            if is_stopped() { return Err(GhostError::Stopped); }
            let current = read(&by)?;
            let satisfied = match pred {
                "equals" => current == expected,
                "contains" => current.contains(expected),
                "changes" => current != initial,
                other => return Err(GhostError::Vision(format!(
                    "wait_for_value: unknown predicate '{other}'; use equals|contains|changes"))),
            };
            if satisfied {
                return Ok(current);
            }
            if start.elapsed() >= deadline {
                return Err(GhostError::Timeout {
                    action: format!("wait_for_value:{by:?}:{pred}={expected:?}"),
                    ms: timeout_ms,
                });
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let backoff = if elapsed_ms < 500 { 25 } else if elapsed_ms < 2000 { 75 } else { 150 };
            if let Ok(s) = bus.wait_for_change(last_seq, backoff).await {
                last_seq = s;
            }
        }
    }

    /// Fill each `(locator, text)` pair, optionally click submit, then wait for idle.
    pub async fn fill_form(
        &self,
        fields: &[(By, String)],
        submit: Option<By>,
        idle_timeout_ms: u64,
    ) -> Result<()> {
        crate::error::ensure_not_stopped()?;
        for (by, text) in fields {
            let el = self.find(by.clone()).await?;
            el.click()?;
            crate::engine::input::keyboard::type_text(text).map_err(GhostError::Core)?;
        }
        if let Some(sub) = submit {
            let el = self.find(sub).await?;
            el.click()?;
            self.wait_for_idle(None, 3, idle_timeout_ms).await?;
        }
        Ok(())
    }

    /// PostMessage-based background click: does not steal foreground focus.
    /// Resolves `window_name` via `list_windows`, then sends WM_LBUTTONDOWN/UP to the HWND.
    pub async fn click_background(&self, window_name: &str, client_x: i32, client_y: i32) -> Result<()> {
        if is_stopped() { return Err(GhostError::Stopped); }
        let windows = self.list_windows().await?;
        let target = windows.into_iter()
            .find(|w| w.name.contains(window_name))
            .ok_or_else(|| GhostError::ProcessNotFound { name: window_name.into() })?;
        let hwnd = target.hwnd;
        crate::engine::input::BackgroundClicker::click(hwnd, (client_x, client_y))
            .map_err(GhostError::Core)
    }

    /// Atomic find → set_focus → action → report.
    ///
    /// Resolves the target element by `by`, sets UIA focus, then performs:
    ///   - `action = "click"`: InvokePattern (focus-independent, preferred)
    ///   - `action = "type"`: ValuePattern set (focus-independent, preferred)
    ///
    /// Returns `{ok, name, rect}` on success.
    ///
    /// This eliminates the cross-call focus race: instead of focus_window + find + click
    /// in three separate MCP round-trips, one ghost_act call does them atomically.
    pub async fn act(&self, by: By, action: &str, text: Option<&str>) -> Result<serde_json::Value> {
        crate::error::ensure_not_stopped()?;
        // find() already upserts into the locator cache on success.
        let el = self.find(by).await?;
        self.act_on_element(el, action, text).await
    }

    /// Collect all elements in the FOREGROUND window matching name and/or role
    /// (both criteria AND-combined when both given). Enables disambiguation:
    /// callers pick the nth match instead of trusting first-match-wins.
    pub async fn find_all_foreground(
        &self,
        name: Option<&str>,
        role: Option<&str>,
        cap: usize,
    ) -> Result<Vec<crate::GhostElement>> {
        let hwnd = crate::tiers::foreground_hwnd();
        if hwnd == 0 {
            return Err(GhostError::Core(crate::engine::error::CoreError::WindowGone));
        }
        let els = self.tree
            .find_all_in_hwnd(hwnd, name, role, cap)
            .map_err(GhostError::Core)?;
        Ok(els.into_iter().map(crate::GhostElement::new).collect())
    }

    /// Extract readable text from a window (or the foreground scope handled by
    /// the caller). Cheap page/app READING without screenshots. With the
    /// handle the target resolver chose (`hwnd_hint`), that window is read -
    /// not the first window whose title contains `window`, which read the
    /// decoy's text while the response named the target (C9,
    /// docs/benches/2026-11-26-stage-6b/c9-before).
    pub async fn read_text(&self, window: Option<&str>, max_chars: usize, hwnd_hint: Option<isize>) -> Result<(String, bool)> {
        match read_scope(window, hwnd_hint, cfg!(windows)) {
            #[cfg(windows)]
            ReadScope::Handle(h) => {
                if crate::engine::system::window_rect(h).is_none() {
                    return Err(GhostError::ProcessNotFound {
                        name: format!(
                            "the window resolved for '{}' (ghost_see mode=text: it has closed; nothing was read)",
                            window.unwrap_or("the anchor")
                        ),
                    });
                }
                self.tree.collect_text_in_hwnd(h, max_chars).map_err(GhostError::Core)
            }
            #[cfg(not(windows))]
            ReadScope::Handle(_) => unreachable!("read_scope never picks a handle off Windows"),
            ReadScope::Title(w) => self.tree.collect_text(Some(w), max_chars).map_err(GhostError::Core),
            ReadScope::Foreground => self.tree.collect_text(None, max_chars).map_err(GhostError::Core),
        }
    }

    /// Dispatch an action against an already-resolved element, with foreground
    /// anchoring and screen-delta verification. Shared by act() and the
    /// index-selected (nth-match) path.
    pub async fn act_on_element(
        &self,
        mut el: crate::GhostElement,
        action: &str,
        text: Option<&str>,
    ) -> Result<serde_json::Value> {
        crate::error::ensure_not_stopped()?;
        let name = el.name();

        // Fail fast on disabled controls for ALL actions - the coordinate paths
        // (double_click/right_click/hover) previously bypassed the click/type
        // disabled guard and clicked a dead control, returning a misleading ok.
        if el.is_definitely_disabled() {
            return Err(GhostError::ElementNotInteractable {
                element: name,
                reason: "element is disabled".into(),
            });
        }

        // If the element is scrolled out of view, bring it into view first so its
        // rect is live (a stale off-screen rect makes clicks land on empty space).
        if el.is_offscreen() {
            let _ = el.scroll_into_view();
            // Give the container a beat to settle its layout before re-reading.
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let rect = el.bounding_rect();
        let secure = el.is_secure();

        // Anchor the OS foreground to the window that owns the target element.
        // UIA SetFocus alone fails silently for a background console process
        // (foreground-lock timeout), and every SendInput fallback (double_click,
        // right_click, pattern-miss type path) routes to whichever window holds
        // OS focus - which between MCP calls is usually the client's terminal.
        let focus_confirmed = match rect {
            Some((l, t, r, b)) => {
                let (cx, cy) = ((l + r) / 2, (t + b) / 2);
                tokio::task::spawn_blocking(move || {
                    crate::engine::uia::tree::focus_window_under_point(cx, cy)
                })
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(false)
            }
            None => false,
        };
        // The window this call raised, when it did: checked again after the
        // action so a window that ends up hidden (not visible, not minimised)
        // is shown again instead of vanishing on the user.
        let raised: Option<isize> = if focus_confirmed {
            Some(crate::engine::system::foreground_window())
        } else {
            None
        };
        // Best-effort UIA focus on top (non-fatal: InvokePattern/ValuePattern work without it)
        let _ = el.set_focus();

        // Reject unknown actions once, up front, before the retry loop.
        if !matches!(action, "click" | "type" | "double_click" | "right_click" | "hover") {
            return Err(GhostError::Vision(format!("ghost_act: unknown action '{action}'; use click|type|double_click|right_click|hover")));
        }

        // Retry-until-verified: dispatch, then check for a screen change. If the
        // action produced NO detected change, re-focus and dispatch once more.
        //
        // ONLY `type` is retryable - it is idempotent (ValuePattern.SetValue and
        // the clear-then-type fallback both REPLACE the field, so a second
        // dispatch can't double the text). click/double_click/right_click are
        // NOT retried: a verified=false is ambiguous (the effect may simply be
        // slower than the ~240ms verify window, e.g. a Submit that navigates), so
        // re-clicking risks a double-submit / double-charge / double-delete.
        // Those actions dispatch once and report verified honestly instead.
        let retryable = action == "type";
        let mut verification;
        let mut attempts = 0u32;
        // Set when `type` is verified by reading the field back (see reads_back_type).
        let mut typed_back: Option<TypedBack> = None;
        // Whether the text went in as key events: a web text area is typed that
        // way when it is confirmed in front and focused and the text is plain
        // (see keys_only_insert), and otherwise set through accessibility.
        let web_text_area = action == "type" && el.is_web_text_area();
        let mut typed_by_keys = false;
        loop {
            attempts += 1;

            // MEDIUM-5: snapshot the foreground HWND before the action to detect focus changes.
            let fg_before = crate::engine::system::foreground_window();
            // The field's value before the dispatch, for the read-back to judge against.
            let before_value = (action == "type" && reads_back_type(&el)).then(|| el.typed_value());
            // LOW-9/HIGH-2: capture the foreground region off the tokio thread.
            let capture_rect = self.foreground_window_rect();
            let before_capture = if before_value.is_some() {
                None
            } else {
                tokio::task::spawn_blocking(move || capture_region_raw(capture_rect))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
            };

            match action {
                "click" => el.click()?,
                "type" => {
                    let t = text.ok_or_else(|| GhostError::Vision("ghost_act: action=type requires text param".into()))?;
                    if web_text_area && focus_confirmed && keys_only_insert(t) && el.focus_for_keys() {
                        // Real key events reach the page's own script, which an
                        // accessibility write into a contenteditable never does. Empty
                        // the field first (the write does not need the page to hear it),
                        // then type into the focused field.
                        el.type_text("")?;
                        crate::engine::input::keyboard::type_text(t).map_err(GhostError::Core)?;
                        typed_by_keys = true;
                    } else {
                        el.type_text(t)?;
                    }
                }
                // HIGH-2: no clean UIA pattern - dispatch coordinate equivalents.
                "double_click" | "right_click" | "hover" => {
                    let (cx, cy) = rect.map(|(l, t, r, b)| ((l + r) / 2, (t + b) / 2))
                        .ok_or_else(|| GhostError::Vision(format!("ghost_act: action={action} requires element with bounding rect")))?;
                    match action {
                        "double_click" => self.double_click_at(cx, cy).await?,
                        "right_click" => self.right_click_at(cx, cy).await?,
                        "hover" => self.hover(cx, cy).await?,
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            }

            // A readable field is verified by what it holds now, not by a pixel
            // change: a caret blink or focus ring is enough to move the pixels.
            if let (Some(before), Some(t)) = (before_value.as_deref(), text) {
                let (back_el, back) = read_back_typed(el, secure, before, t).await;
                el = back_el;
                verification = None;
                let retry = back.unchanged && attempts < 2;
                typed_back = Some(back);
                if !retry {
                    break;
                }
            } else {
                // Adaptive post-action verification: fast UIs confirm on the first
                // ~40ms capture; async renders get up to ~240ms before "no change".
                verification = self.verify_screen_change(before_capture, fg_before).await;

                let changed = verification.as_ref().map(|v| v.changed).unwrap_or(false);
                let can_verify = verification.is_some();
                if changed || !retryable || !can_verify || attempts >= 2 {
                    break;
                }
            }
            // No change and we can verify - re-anchor focus and try once more.
            if let Some((l, t, r, b)) = rect {
                let (cx, cy) = ((l + r) / 2, (t + b) / 2);
                let _ = tokio::task::spawn_blocking(move || {
                    crate::engine::uia::tree::focus_window_under_point(cx, cy)
                }).await;
            }
            let _ = el.set_focus();
        }

        // Paste fallback: if a `type` still shows no change after keystroke
        // retries, the target is likely a rich-text web editor (Monaco,
        // ProseMirror) that ignores both SetValue and synthesized keystrokes but
        // honors a real paste. Escalate once via clipboard paste (save/restore).
        //
        // Gated to EDITABLE elements and made idempotent (select-all before
        // paste = replace): if the earlier type actually worked but verify simply
        // missed a small change (false negative), clear+paste re-produces the SAME
        // final content instead of doubling it.
        let mut used_paste = false;
        let no_effect = match &typed_back {
            Some(b) => b.unchanged,
            None => verification.as_ref().map(|v| !v.changed).unwrap_or(false),
        };
        // The clear and the paste go to whatever has the keyboard focus. On macOS
        // a swallowed write gets here even when the window could not be raised,
        // and they would then empty a field of the app the human is using.
        let keys_reach = |el: &crate::GhostElement| !cfg!(target_os = "macos") || el.focus_for_keys();
        if action == "type" && el.is_editable() && no_effect && keys_reach(&el) {
            if let Some(t) = text {
                let _ = el.set_focus();
                let fg_before = crate::engine::system::foreground_window();
                let before_value = typed_back.is_some().then(|| el.typed_value());
                let capture_rect = self.foreground_window_rect();
                let before_capture = tokio::task::spawn_blocking(move || capture_region_raw(capture_rect))
                    .await.ok().and_then(|r| r.ok());
                let _ = crate::engine::input::keyboard::clear_focused_field();
                if self.paste_text(t).await.is_ok() {
                    used_paste = true;
                    match before_value {
                        // Read the field back again, judged against what it held before the paste.
                        Some(before) => {
                            let (_, back) = read_back_typed(el, secure, &before, t).await;
                            typed_back = Some(back);
                        }
                        None => verification = self.verify_screen_change(before_capture, fg_before).await,
                    }
                }
            }
        }

        // A raised window must still be there when we are done. If the action
        // left it hidden, show it again (without activating) and say so.
        let window_restored = raised
            .map(crate::engine::uia::tree::restore_if_hidden)
            .unwrap_or(false);

        let rect_json = rect.map(|(l, t, r, b)| serde_json::json!({"left": l, "top": t, "right": r, "bottom": b}))
            .unwrap_or(serde_json::Value::Null);
        let mut out = Self::act_result_json(name.into(), rect_json, verification, focus_confirmed);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("attempts".into(), serde_json::json!(attempts));
            if secure {
                obj.insert("secure".into(), serde_json::json!(true));
            }
            match typed_back {
                Some(mut b) => {
                    if b.verified == Some(true) && web_text_area && !typed_by_keys {
                        b.verified = None;
                        b.note = Some(WEB_TEXT_AREA_NOTE.into());
                    }
                    obj.insert("verified".into(), serde_json::json!(b.verified));
                    obj.insert("verified_by".into(), serde_json::json!("read_back"));
                    if let Some(n) = b.note {
                        obj.insert("note".into(), serde_json::json!(n));
                    }
                }
                #[cfg(target_os = "macos")]
                None if action == "type" => {
                    obj.insert("verified_by".into(), serde_json::json!("screen_change"));
                    obj.insert(
                        "note".into(),
                        serde_json::json!("this field's value is not readable, so verified only means the screen changed, not that the text landed"),
                    );
                }
                None => {}
            }
            if used_paste {
                obj.insert("used_paste_fallback".into(), serde_json::json!(true));
            }
            if window_restored {
                obj.insert("window_restored".into(), serde_json::json!(true));
                obj.insert(
                    "warning".into(),
                    serde_json::json!("the target window was hidden after the action and has been shown again"),
                );
            }
        }
        Ok(out)
    }

    /// Pick the element an ACTION by name most plausibly means: an exact
    /// (case-insensitive) name beats a substring hit, an interactive role beats
    /// a pane or text node, and walk order breaks ties. `None` when `all` is
    /// empty. Shared by the user-desktop and hidden-desktop background routes.
    pub(crate) fn rank_for_action(
        all: Vec<crate::engine::uia::element::UiaElement>,
        name: &str,
    ) -> Option<crate::engine::uia::element::UiaElement> {
        let wanted = name.to_lowercase();
        let mut best: Option<(u8, crate::engine::uia::element::UiaElement)> = None;
        for el in all {
            let mut score = 0u8;
            if el.name().to_lowercase() == wanted {
                score += 2;
            }
            if crate::engine::uia::patterns::is_interactive_control(el.control_type()) {
                score += 1;
            }
            if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, el));
            }
        }
        best.map(|(_, el)| el)
    }

    /// Background action: act on an element inside a NAMED window without
    /// bringing it to the foreground or moving the real cursor. This is the
    /// agent-harness mode - an agent can drive an app while the human keeps
    /// working in another window.
    ///
    /// Dispatch is UIA-pattern-only: `click` -> InvokePattern, `type` ->
    /// ValuePattern.SetValue. If the element exposes no such pattern the call
    /// errors (`NotActionableInBackground`) rather than silently stealing focus.
    /// `double_click`/`right_click`/`hover` are coordinate-only and are rejected.
    ///
    /// Verification never needs the window visible: `type` is confirmed by
    /// reading ValuePattern.CurrentValue back; `click` is confirmed by a
    /// PrintWindow before/after delta (works on occluded windows), falling back
    /// to `verified: null` when PrintWindow can't render the surface.
    ///
    /// The result reports `focus_preserved` and `cursor_preserved` so a caller
    /// can confirm the desktop was not disturbed.
    ///
    /// The parameters mirror the `ghost_act` tool's own: window, locator,
    /// action, text, index, the resolved handle, and the role filter that
    /// narrows an indexed name lookup. Bundling them would only move the count.
    #[allow(clippy::too_many_arguments)]
    pub async fn act_background(
        &self,
        window: &str,
        by: By,
        action: &str,
        text: Option<&str>,
        index: Option<usize>,
        hwnd_hint: Option<isize>,
        role_filter: Option<&str>,
    ) -> Result<serde_json::Value> {

        if is_stopped() { return Err(GhostError::Stopped); }
        if !matches!(action, "click" | "type" | "double_click" | "right_click" | "hover") {
            return Err(GhostError::Vision(format!(
                "ghost_act background: unknown action '{action}' (use click|type|double_click|right_click|hover)"
            )));
        }

        // Resolve the target window: by the handle the caller already resolved
        // when it is still open (a title can change between resolution and
        // action - a page rewriting document.title on every click did exactly
        // that), otherwise by partial name. Minimised windows are skipped.
        let windows_list = core_list_windows().map_err(GhostError::Core)?;
        let win = pick_window(&windows_list, window, hwnd_hint).map_err(|m| m.explain("ghost_act", window))?;
        let hwnd_raw = win.hwnd;
        let hwnd = win.hwnd;

        // Snapshot desktop state so we can prove we did not disturb it.
        let fg_before = crate::engine::system::foreground_window();
        let cur_before = crate::engine::system::cursor_pos();

        // Find the element WITHIN that window's subtree - no foreground, no set_focus.
        // Chromium builds its accessibility tree lazily: the first UIA query on a
        // fresh window switches it on and sees almost nothing, so a miss on a
        // Chromium window is retried once after a short pause.
        // For action=type by NAME the label next to a field carries the field's
        // name and comes first in the tree (the Win32 proxy names an EDIT after
        // its STATIC), so among the name matches the first editable role wins.
        // An explicit `index` is the caller disambiguating duplicates (several
        // "Close" buttons): it selects the nth match outright, on every route.
        // Before 0.21.1 this path took the first name match and ignored `index`,
        // which once clicked a window's title-bar Close instead of a dialog's.
        let lookup = || match (&by, index) {
            (By::Description(d), _) => Err(GhostError::Vision(format!(
                "ghost_act background: description targets need vision grounding (foreground); desc={d}"
            ))),
            (_, Some(i)) => {
                // name+role AND-combine on the indexed path, like ghost_find's.
                let (n, r) = match &by {
                    By::Name(n) => (Some(n.as_str()), role_filter),
                    By::Role(r) => (None, Some(r.as_str())),
                    By::Description(_) => (None, None),
                };
                let all = self.tree.find_all_in_hwnd(hwnd, n, r, (i + 1).max(50)).map_err(GhostError::Core)?;
                let total = all.len();
                if total == 0 {
                    // Nothing at all: let the Chromium lazy-tree retry below and
                    // the ordinary not-found path handle it.
                    return Ok(None);
                }
                match all.into_iter().nth(i) {
                    Some(e) => Ok(Some(e)),
                    None => Err(GhostError::ElementNotFound {
                        query: format!("{by:?} index {i} in window '{window}' (found {total} matches)"),
                        screenshot: None,
                    }),
                }
            }
            (By::Name(n), None) if action == "type" => {
                let all = self.tree.find_all_in_hwnd(hwnd, Some(n), role_filter, 16).map_err(GhostError::Core)?;
                let pos = all
                    .iter()
                    .position(|el| crate::engine::uia::patterns::is_editable_role(el.control_type()))
                    .unwrap_or(0);
                Ok(all.into_iter().nth(pos))
            }
            (By::Name(n), None) => {
                // A substring match can land on a title, a pane or a text node
                // that merely CONTAINS the name (a page whose title says
                // "clicked:same" while the caller wants the "Same" button, and
                // the title walks first). For an action, an exact name and an
                // interactive role outrank a bare substring hit. An explicit
                // `role` narrows the candidates first - it is the fix the
                // not-clickable error recommends, so it must actually apply here.
                let all = self.tree.find_all_in_hwnd(hwnd, Some(n), role_filter, 16).map_err(GhostError::Core)?;
                Ok(Self::rank_for_action(all, n))
            }
            (By::Role(r), None) => self.tree.find_by_role_in_hwnd(hwnd, r).map_err(GhostError::Core),
        };
        // The raw COM element must not be alive across the await (it is not
        // Send), so the retry arm holds nothing while it sleeps.
        let el = match lookup()? {
            Some(e) => Some(e),
            None if is_chromium_window(hwnd) => {
                tokio::time::sleep(Duration::from_millis(450)).await;
                lookup()?
            }
            None => None,
        };
        let el = el.map(crate::GhostElement::new).ok_or_else(|| GhostError::ElementNotFound {
            query: format!("{by:?} in window '{window}'"),
            screenshot: None,
        })?;
        let name = el.name();
        // Refuse a disabled control before dispatching anything, for every
        // action, exactly as the foreground path (act_on_element) and the hidden
        // desktop path do. This path used to post BM_CLICK to it (or WM_SETTEXT
        // into a disabled edit) and answer ok:true.
        if el.is_definitely_disabled() {
            return Err(GhostError::ElementNotInteractable {
                element: name,
                reason: "element is disabled".into(),
            });
        }
        let rect = el.bounding_rect();
        let secure = el.is_secure();
        let web_text_area = el.is_web_text_area();

        // A nonzero native window handle means the control is a real Win32 window
        // we can drive with posted messages (BM_CLICK / WM_SETTEXT / WM_LBUTTON*) - 
        // TRULY non-activating. UIA Invoke/SetValue providers, by contrast,
        // activate the target window, so they're only a last-resort fallback for
        // windowless (UWP/WinUI/Chromium) controls, and we flag when we use them.
        let ctrl_hwnd = el.native_window_handle();
        const UIA_BUTTON: u32 = 50000;

        // Element screen centre (for message-posted mouse actions).
        let screen_center = rect.map(|(l, t, r, b)| ((l + r) / 2, (t + b) / 2)).unwrap_or((0, 0));
        // Guard: mouse actions other than click need a windowed control (no
        // non-activating UIA equivalent for double/right/hover).
        let needs_hwnd = |act: &str| -> Result<()> {
            if ctrl_hwnd == 0 {
                return Err(GhostError::Vision(format!(
                    "ghost_act background: {act} needs a windowed control, but this one is windowless (UWP/WinUI/Chromium) — use foreground"
                )));
            }
            Ok(())
        };

        let mut typed_via: &str = "";
        // The note of a type into a secure field or a web text area, which replaces the generic one.
        let mut type_note: Option<String> = None;
        // Which background route delivered a click (see BackgroundClickMethod).
        let mut click_method: Option<&'static str> = None;
        let mut verified_by: Option<crate::click_verify::Signal> = None;
        // Set the moment a rung is seen to have taken the human's foreground
        // (see foreground_guard_end); the hand-back happens right there, before
        // any read-back wait, so the theft lasts milliseconds, not the call.
        let mut focus_guard: Option<serde_json::Value> = None;
        let (verified, note): (Option<bool>, Option<&str>) = match action {
            "type" => {
                let t = text.ok_or_else(|| GhostError::Vision("ghost_act: action=type requires text param".into()))?;
                // A macOS element's handle is its AX window's, not a control to post
                // WM_SETTEXT to, so it is always typed through the value rung.
                let via_message = ctrl_hwnd != 0 && !cfg!(target_os = "macos");
                let mut rung: &str;
                let mut note: Option<&str> = None;
                if via_message && !settext_ok(ctrl_hwnd, el.control_type()) {
                    // WM_SETTEXT on a label or button rewrites its caption, and
                    // that caption would then read back as the typed text.
                    return Err(GhostError::ElementNotInteractable {
                        element: name,
                        reason: format!(
                            "'{}' is not a text field ({}); type into an edit control",
                            el.name(),
                            crate::engine::uia::element::role_id_to_name(el.control_type())
                        ),
                    });
                }
                // Judge the read-back against what the field held before, so
                // text that was already there does not pass as typed.
                let before = el.typed_value();
                let first_before = before.clone();
                if via_message {
                    // Real Win32 control: WM_SETTEXT. A failure here PROPAGATES -
                    // we do NOT silently fall back to the focus-stealing UIA path.
                    crate::engine::input::BackgroundClicker::set_text(ctrl_hwnd, t).map_err(GhostError::Core)?;
                    rung = "wm_settext";
                } else {
                    // Windowless control - UIA ValuePattern (may activate the window).
                    rung = "value_pattern";
                    if let Err(e) = el.type_text_background(t) {
                        // No ValuePattern (contenteditable editors, some custom
                        // widgets): go straight to the keystroke rung below.
                        // macOS has no such rung, so there only a field without a
                        // settable value goes on (to be refused below); a stop, a
                        // missing permission or a dead element keeps its own error.
                        #[cfg(target_os = "macos")]
                        if !matches!(e, GhostError::Core(crate::engine::error::CoreError::Unsupported { .. })) {
                            return Err(e);
                        }
                        tracing::debug!("ValuePattern type failed, trying posted keys: {e}");
                        rung = "";
                    }
                    focus_guard = self.foreground_guard_end(hwnd_raw, win.pid, fg_before).await;
                }
                // `None` here: the first rung dispatched nothing.
                let (el, mut outcome) =
                    if rung.is_empty() { (el, None) } else { read_back_matches(el, &before, t, true).await };
                // A secure field's value is bullets (see secure_typed_verdict).
                let mut value_now = if secure { el.typed_value() } else { String::new() };
                // A field that reformats what it is given ("12" -> "$12.00")
                // never reads back verbatim; posting the keys after it typed
                // the text twice. Only an unchanged field gets the next rung.
                //
                // macOS has no posted-key rung (its BackgroundClicker is Unsupported), so
                // a field that ignored the value write is reported unchanged below.
                if !via_message && posted_keys_may_follow(outcome) && cfg!(not(target_os = "macos")) {
                    // Second rung: give the field focus with a posted click at its
                    // centre, then post the characters to whatever the window's
                    // thread now reports as focused. Verified by the same read-back;
                    // proven with the window active, unproven while inactive.
                    let (sx, sy) = screen_center;
                    crate::engine::input::BackgroundClicker::click_screen(hwnd_raw, sx, sy).map_err(GhostError::Core)?;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let target = crate::engine::input::BackgroundClicker::focused_control(hwnd_raw);
                    let before = el.typed_value();
                    for ch in t.chars() {
                        crate::engine::input::BackgroundClicker::send_char(target, ch).map_err(GhostError::Core)?;
                    }
                    rung = "posted_keys";
                    if focus_guard.is_none() {
                        focus_guard = self.foreground_guard_end_within(hwnd_raw, win.pid, fg_before, 0, 60).await;
                    }
                    let (el, second) = read_back_matches(el, &before, t, false).await;
                    outcome = second;
                    if secure {
                        value_now = el.typed_value();
                    }
                    if outcome == Some(Typed::Unchanged) {
                        note = Some("neither the UIA ValuePattern nor posted keystrokes read back the text; the control may be framework-controlled - confirm by other means or use the foreground policy");
                    }
                } else if rung.is_empty() {
                    // Only macOS gets here: nothing was typed, and nothing else can type in the background.
                    return Err(GhostError::ElementNotInteractable {
                        element: name,
                        reason: "has no settable AXValue, and macOS has no background keystroke route; use the foreground policy".into(),
                    });
                }
                let (mut ok, verdict_note) = if secure {
                    let (verified, n) = secure_typed_verdict(&first_before, &value_now, t);
                    type_note = Some(n);
                    (verified, None)
                } else {
                    typed_verdict(outcome)
                };
                if ok == Some(true) && web_text_area {
                    // The DOM holds the text, but the page may not have been told.
                    ok = None;
                    type_note = Some(WEB_TEXT_AREA_NOTE.into());
                }
                if note.is_none() {
                    note = verdict_note;
                }
                if note.is_none() && rung == "value_pattern" {
                    note = Some("typed via UIA ValuePattern (windowless control) - the window may have activated; check focus_preserved");
                } else if note.is_none() && rung == "posted_keys" {
                    note = Some("ValuePattern did not take; typed via a posted click + posted keystrokes and the field read the text back");
                }
                typed_via = rung;
                (ok, note)
            }
            "click" => {
                let before = crate::engine::capture::capture_window_printwindow(hwnd_raw).ok();
                let title_before = window_title_of(hwnd_raw);
                let state_before = (el.name(), el.get_text());
                let mut fallback_uia = false;
                if ctrl_hwnd != 0 {
                    if el.control_type() == UIA_BUTTON {
                        crate::engine::input::BackgroundClicker::button_click(ctrl_hwnd).map_err(GhostError::Core)?;
                    } else {
                        let (sx, sy) = screen_center;
                        crate::engine::input::BackgroundClicker::click_screen(ctrl_hwnd, sx, sy).map_err(GhostError::Core)?;
                    }
                } else {
                    fallback_uia = true;
                    let first = match el.click_background_method() {
                        // The element went away between the walk and the invoke -
                        // Chromium rebuilds its tree after every DOM change. Nothing
                        // was clicked, so resolving once more and invoking the fresh
                        // element cannot double-click.
                        Err(GhostError::Core(crate::engine::error::CoreError::Win32 { code, .. }))
                            if code == crate::engine::uia::patterns::UIA_E_ELEMENTNOTAVAILABLE =>
                        {
                            let fresh = lookup()?
                                .map(crate::GhostElement::new)
                                .ok_or_else(|| GhostError::ElementNotFound {
                                    query: format!("{by:?} in window '{window}' (element went away before the click)"),
                                    screenshot: None,
                                })?;
                            fresh.click_background_method()
                        }
                        other => other,
                    };
                    match first {
                        Ok(m) => click_method = Some(m),
                        // A name is a substring match over EVERY element, titles
                        // and text included, so a match can be something that
                        // cannot be clicked. Say what it was and how to narrow it.
                        Err(GhostError::Core(crate::engine::error::CoreError::NotActionableInBackground { .. }))
                            if !crate::engine::uia::patterns::is_interactive_control(el.control_type()) =>
                        {
                            return Err(GhostError::Vision(format!(
                                "ghost_act background: the match for {by:?}{} is a {} named {:?}, which cannot be \
                                 clicked. Name matching is a substring match over every element (titles and text \
                                 included); add role=button (or the control's role) so only controls count, or \
                                 check ghost_find with the same name and index first",
                                index.map(|i| format!(" at index {i}")).unwrap_or_default(),
                                crate::engine::uia::patterns::role_name(el.control_type()),
                                el.name(),
                            )));
                        }
                        // A real control with no click pattern at all: the
                        // keyboard rung (UIA focus + posted Enter/Space). Still
                        // never the foreground and never the cursor; before this
                        // the call failed here and agents unlocked the
                        // foreground policy to get a coordinate click.
                        Err(GhostError::Core(crate::engine::error::CoreError::NotActionableInBackground { .. })) => {
                            match el.focus_activate_background(hwnd_raw) {
                                Ok(m) => click_method = Some(m),
                                Err(e) => {
                                    return Err(GhostError::Vision(format!(
                                        "ghost_act background: no background route could click the {} named {:?}: \
                                         tried Invoke, Toggle, SelectionItem, ExpandCollapse, the default action and \
                                         keyboard focus + Enter/Space ({e}). Nothing was clicked and the foreground was \
                                         not touched. Next: ghost_find with role= to pick the real control (a parent \
                                         button or link), or ghost_tab_click with a CSS selector when the window is a \
                                         CDP browser",
                                        crate::engine::uia::patterns::role_name(el.control_type()),
                                        el.name(),
                                    )));
                                }
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                // A posted click is handled by the target's thread a moment
                // later, so the effect is polled for (see click_verify). An
                // observed effect proves that thread has run the click, which is
                // also what the foreground guard below needs to wait for. A UIA
                // Invoke fallback can activate the window late, so it keeps the
                // full settle before the guard looks. Pixels are the whole
                // window, not the control's rect: a click's effect is often a
                // status line or pane elsewhere (the reason the rect-scoped
                // check missed every testbed click).
                let ((changed, by), _el) =
                    poll_click_effect(hwnd_raw, el, &before, &title_before, &state_before, fallback_uia).await;
                verified_by = by;
                focus_guard = self.foreground_guard_end(hwnd_raw, win.pid, fg_before).await;
                let note = if fallback_uia {
                    Some(match click_method {
                        Some("focus_enter") | Some("focus_space") => "clicked via UIA keyboard focus + a posted activation key (no click pattern on this control); the foreground was not requested - check verified",
                        Some("focus") => "focused the field via UIA (clicking a text field focuses it); type next",
                        Some("invoke") | Some("invoke_parent") | None => "clicked via UIA Invoke (windowless control) — the window may have activated; check focus_preserved",
                        Some(_) => "clicked via a UIA pattern (see click_method) — the window may have activated; check focus_preserved",
                    })
                } else if changed.is_none() {
                    Some("background click posted; PrintWindow couldn't verify the effect — read state to confirm")
                } else if changed == Some(false) {
                    Some("background click posted (focus preserved); within 80 ms neither the window title, the element's name/value nor the window's pixels changed — read state to confirm")
                } else { None };
                (changed, note)
            }
            "double_click" => {
                needs_hwnd("double_click")?;
                let before = crate::engine::capture::capture_window_printwindow(hwnd_raw).ok();
                let title_before = window_title_of(hwnd_raw);
                let state_before = (el.name(), el.get_text());
                let (sx, sy) = screen_center;
                crate::engine::input::BackgroundClicker::double_click_screen(ctrl_hwnd, sx, sy).map_err(GhostError::Core)?;
                // Verified like a click: the control's own rect, which this
                // compared before, missed 20/20 real double-clicks.
                let ((changed, by), _el) =
                    poll_click_effect(hwnd_raw, el, &before, &title_before, &state_before, false).await;
                verified_by = by;
                let note = match changed {
                    None => Some("background double_click posted (focus preserved); PrintWindow couldn't verify the effect — read state to confirm"),
                    Some(false) => Some("background double_click posted (focus preserved); within 80 ms neither the window title, the element's name/value nor the window's pixels changed — read state to confirm"),
                    Some(true) => None,
                };
                (changed, note)
            }
            "right_click" => {
                needs_hwnd("right_click")?;
                let (sx, sy) = screen_center;
                crate::engine::input::BackgroundClicker::right_click_screen(ctrl_hwnd, sx, sy).map_err(GhostError::Core)?;
                // A context menu opens as a separate popup window outside this
                // window's pixels - not verifiable via PrintWindow here.
                (None, Some("background right_click posted (focus preserved); the context menu is a separate popup — screenshot/read to confirm"))
            }
            "hover" => {
                needs_hwnd("hover")?;
                let (sx, sy) = screen_center;
                crate::engine::input::BackgroundClicker::hover_screen(ctrl_hwnd, sx, sy).map_err(GhostError::Core)?;
                (None, Some("background hover posted (focus preserved); WM_MOUSEMOVE reaches the control but no OS cursor moves, so hover visuals may not render"))
            }
            _ => unreachable!(),
        };

        // Confirm we did not disturb the desktop.
        let fg_after = crate::engine::system::foreground_window();
        let cur_after = crate::engine::system::cursor_pos();
        let focus_preserved = fg_before == fg_after && focus_guard.is_none();
        let cursor_preserved = cursor_unchanged(cur_before, cur_after);

        let rect_json = rect.map(|(l, t, r, b)| serde_json::json!({"left": l, "top": t, "right": r, "bottom": b}))
            .unwrap_or(serde_json::Value::Null);
        let mut out = serde_json::json!({
            "ok": true,
            "mode": "background",
            "action": action,
            "via": typed_via,
            "name": name,
            "rect": rect_json,
            "window": win.name,
            "verified": verified,
            "focus_preserved": focus_preserved,
            "cursor_preserved": cursor_preserved,
        });
        if let (Some(obj), Some(n)) = (out.as_object_mut(), note) {
            obj.insert("note".into(), serde_json::Value::String(n.into()));
        }
        if let (Some(obj), Some(by)) = (out.as_object_mut(), verified_by) {
            obj.insert("verified_by".into(), serde_json::Value::String(by.as_str().into()));
        }
        if let (Some(obj), Some(m)) = (out.as_object_mut(), click_method) {
            obj.insert("click_method".into(), serde_json::Value::String(m.into()));
        }
        if let (Some(obj), Some(i)) = (out.as_object_mut(), index) {
            obj.insert("index".into(), serde_json::json!(i));
        }
        if let (Some(obj), Some(g)) = (out.as_object_mut(), focus_guard) {
            obj.insert("focus_guard".into(), g);
        }
        if let (Some(obj), true) = (out.as_object_mut(), secure) {
            obj.insert("secure".into(), serde_json::json!(true));
        }
        if let (Some(obj), Some(n)) = (out.as_object_mut(), type_note) {
            obj.insert("note".into(), serde_json::Value::String(n));
        }
        Ok(out)
    }

    /// Background key input: post a SINGLE key to a named window's focused control
    /// without foreground or cursor movement. `key` is one key name ("Enter",
    /// "Tab", "F5", "a"). Modifier combos are rejected upstream (posting can't set
    /// the modifier state apps read). Returns {focus_preserved, cursor_preserved}.
    ///
    /// `settle_ms` is how long to keep watching for the target taking the
    /// foreground after the key is posted. A theft already visible is always
    /// handed back; pass 0 when the caller runs its own watch right after (the
    /// MCP server's post-call guard does, for 100 ms), since two back-to-back
    /// watches for the same theft only added their lengths to every key.
    pub async fn key_background(&self, window: &str, key: &str, hwnd_hint: Option<isize>, settle_ms: u64) -> Result<serde_json::Value> {

        if is_stopped() { return Err(GhostError::Stopped); }
        let windows_list = core_list_windows().map_err(GhostError::Core)?;
        let win = pick_window(&windows_list, window, hwnd_hint).map_err(|m| m.explain("ghost_key", window))?;
        let win_hwnd = win.hwnd;
        let target = crate::engine::input::BackgroundClicker::focused_control(win_hwnd);
        // focused_control falls back to the top-level frame when nothing in the
        // window's thread holds focus - a key posted to the frame usually has no
        // text-editing effect, so surface it rather than a falsely-clean result.
        let no_focused_control = target == win_hwnd;

        let fg_before = crate::engine::system::foreground_window();
        let cur_before = crate::engine::system::cursor_pos();

        // A single printable char goes as WM_CHAR (edits need WM_CHAR to insert
        // text - a posted WM_KEYDOWN alone won't, with no message pump to translate
        // it). Named keys (Enter/Tab/F5/arrows/Backspace/...) go as a virtual key.
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => {
                crate::engine::input::BackgroundClicker::send_char(target, c).map_err(GhostError::Core)?;
            }
            _ => {
                let vk = crate::engine::input::keyboard::name_to_vk(key).ok_or_else(|| GhostError::Vision(format!(
                    "ghost_key background: unknown key '{key}' (single keys only; combos need foreground)"
                )))?;
                crate::engine::input::BackgroundClicker::send_key(target, vk.0).map_err(GhostError::Core)?;
            }
        }

        let focus_guard = self.foreground_guard_end_within(win_hwnd, win.pid, fg_before, 0, settle_ms).await;
        let fg_after = crate::engine::system::foreground_window();
        let cur_after = crate::engine::system::cursor_pos();
        Ok(serde_json::json!({
            "ok": true, "mode": "background", "key": key, "window": win.name,
            "focus_preserved": fg_before == fg_after && focus_guard.is_none(),
            "focus_guard": focus_guard,
            "cursor_preserved": cursor_unchanged(cur_before, cur_after),
            "verified": serde_json::Value::Null,
            "focused_control": !no_focused_control,
            "note": if no_focused_control {
                "no control held keyboard focus in the background window, so the key went to the top-level frame and likely had no effect — background-click a control first to focus it, then read state"
            } else {
                "key posted to the background window's focused control; read state to confirm effect"
            },
        }))
    }

    /// Background clipboard/edit shortcut: dispatch copy|cut|paste|undo|select_all
    /// to a named window's focused control as a semantic message (WM_COPY etc.) - 
    /// the reliable, background-safe way to do the common Ctrl+ shortcuts without
    /// foreground/cursor change. Returns {focus_preserved, cursor_preserved}.
    pub async fn edit_command_background(&self, window: &str, cmd: &str, hwnd_hint: Option<isize>) -> Result<serde_json::Value> {
        use crate::engine::input::EditCommand;

        if is_stopped() { return Err(GhostError::Stopped); }
        let command = match cmd.to_lowercase().as_str() {
            "copy" => EditCommand::Copy,
            "cut" => EditCommand::Cut,
            "paste" => EditCommand::Paste,
            "undo" => EditCommand::Undo,
            "select_all" | "selectall" => EditCommand::SelectAll,
            other => return Err(GhostError::Vision(format!(
                "ghost_key background: unsupported edit command '{other}' (copy|cut|paste|undo|select_all)"
            ))),
        };
        let windows_list = core_list_windows().map_err(GhostError::Core)?;
        let win = pick_window(&windows_list, window, hwnd_hint).map_err(|m| m.explain("ghost_key", window))?;
        let win_hwnd = win.hwnd;
        let target = crate::engine::input::BackgroundClicker::focused_control(win_hwnd);
        let no_focused_control = target == win_hwnd;

        let fg_before = crate::engine::system::foreground_window();
        let cur_before = crate::engine::system::cursor_pos();

        crate::engine::input::BackgroundClicker::edit_command(target, command).map_err(GhostError::Core)?;

        let fg_after = crate::engine::system::foreground_window();
        let cur_after = crate::engine::system::cursor_pos();
        Ok(serde_json::json!({
            "ok": true, "mode": "background", "command": cmd, "window": win.name,
            "focus_preserved": fg_before == fg_after,
            "cursor_preserved": cursor_unchanged(cur_before, cur_after),
            "verified": serde_json::Value::Null,
            "focused_control": !no_focused_control,
            "note": if no_focused_control {
                "no control held keyboard focus in the background window, so the command went to the top-level frame and likely had no effect — background-click a control first"
            } else {
                "edit command posted to the background window's focused control; read state/clipboard to confirm"
            },
        }))
    }

    /// An element's current value inside a NAMED window, read without focus.
    ///
    /// The read behind `ghost_assert value-equals|value-contains`: the
    /// fill-then-verify check has to look at the window the agent is driving,
    /// never at whatever the human happens to have in front, and it has to
    /// prefer the editable control when a label carries the same accessible
    /// name as its field (`First name` names both the label and the input, and
    /// the label walks first - reading it returns the label's text and the
    /// assert fails against a field that was filled correctly).
    pub async fn window_value(&self, hwnd: isize, by: By, role_filter: Option<&str>) -> Result<String> {
        let name = match &by {
            By::Name(n) => Some(n.clone()),
            _ => None,
        };
        let lookup = || -> Result<Option<crate::engine::uia::element::UiaElement>> {
            crate::value_target::find_value_element(&self.tree, hwnd, &by, role_filter)
        };
        // Chromium builds its accessibility subtree lazily, like every other
        // window-scoped lookup here.
        let el = match lookup()? {
            Some(e) => Some(e),
            None if is_chromium_window(hwnd) => {
                tokio::time::sleep(Duration::from_millis(450)).await;
                lookup()?
            }
            None => None,
        };
        match el {
            // One rule on every platform: the value, else (Windows) the
            // control's own text, else the name for a non-editable role only.
            Some(e) => Ok(crate::element::read_value(&e)),
            None => Err(GhostError::ElementNotFound {
                query: format!("{:?} in window {hwnd:#x}", name.unwrap_or_default()),
                screenshot: None,
            }),
        }
    }

    /// Coordinate-based action with the same focus-anchoring and verification
    /// guarantees as the UIA path. Used for OCR/VLM-grounded dispatch.
    pub async fn act_at(&self, x: i32, y: i32, action: &str, text: Option<&str>) -> Result<serde_json::Value> {
        crate::error::ensure_not_stopped()?;
        // Bring the window under the target point to the foreground BEFORE any input,
        // so clicks/keystrokes land in the window that owns the coordinates.
        let focus_confirmed = tokio::task::spawn_blocking(move || {
            crate::engine::uia::tree::focus_window_under_point(x, y)
        })
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(false);

        // Occlusion diagnostic: what element actually sits at (x,y) right now?
        // This is a blind coordinate dispatch (OCR/VLM tier), so the point may be
        // covered by a modal/tooltip that appeared after grounding. Non-fatal - 
        // surfaced as hit_element so a mis-hit is diagnosable instead of silent.
        // Also capture whether the hit element is a text field, to gate the
        // destructive clear-before-type below (a mis-grounded type onto an
        // Explorer file list must NOT fire Ctrl+A+Delete).
        let hit = self.tree.element_from_point(x, y).ok().flatten();
        let hit_is_editable = hit.as_ref()
            .map(|e| crate::engine::uia::patterns::is_editable_role(e.control_type()))
            .unwrap_or(false);
        let hit_element = hit.map(|e| e.name());

        let fg_before = crate::engine::system::foreground_window();
        let capture_rect = self.foreground_window_rect();
        let before_capture = tokio::task::spawn_blocking(move || capture_region_raw(capture_rect))
            .await
            .ok()
            .and_then(|r| r.ok());

        match action {
            "click" => self.click_at(x, y).await?,
            "type" => {
                let t = text.ok_or_else(|| GhostError::Vision("act_at: action=type requires text param".into()))?;
                self.click_at(x, y).await?;
                // Clear existing content first so type replaces rather than
                // appends - but ONLY when the point is a known text field. On a
                // non-editable hit (a file row, a button, the desktop) Ctrl+A +
                // Delete would select-all + delete, so skip the clear there.
                if hit_is_editable {
                    let _ = crate::engine::input::keyboard::clear_focused_field();
                }
                crate::engine::input::keyboard::type_text(t).map_err(GhostError::Core)?;
            }
            "double_click" => self.double_click_at(x, y).await?,
            "right_click" => self.right_click_at(x, y).await?,
            "hover" => self.hover(x, y).await?,
            other => {
                return Err(GhostError::Vision(format!(
                    "act_at: unknown action '{other}'; use click|type|double_click|right_click|hover"
                )));
            }
        }

        let verification = self.verify_screen_change(before_capture, fg_before).await;
        let mut out = Self::act_result_json(serde_json::Value::Null, serde_json::Value::Null, verification, focus_confirmed);
        if let (Some(obj), Some(hit)) = (out.as_object_mut(), hit_element) {
            obj.insert("hit_element".into(), serde_json::Value::String(hit));
        }
        Ok(out)
    }

    /// Poll for a post-action screen delta on the VERIFY_POLL_MS schedule,
    /// early-exiting as soon as a change is detected.
    async fn verify_screen_change(
        &self,
        before_capture: Option<(Vec<u8>, usize, usize)>,
        fg_before: isize,
    ) -> Option<crate::engine::capture::Verification> {
        let before = before_capture?;
        let mut last = None;
        for delay in VERIFY_POLL_MS {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            // LOW-9: re-query foreground rect each poll (element may have moved/closed).
            let after_rect = self.foreground_window_rect();
            let after_capture = tokio::task::spawn_blocking(move || capture_region_raw(after_rect))
                .await
                .ok()
                .and_then(|r| r.ok());
            if let Some((after, aw, ah)) = after_capture {
                let (ref b, bw, bh) = before;
                if bw == aw && bh == ah {
                    // MEDIUM-5: fg_ok = same window stayed focused, not just any window.
                    let fg_after = crate::engine::system::foreground_window();
                    let fg_ok = fg_before != 0 && fg_before == fg_after;
                    let v = compute_verification(b, &after, bw, bh, fg_ok);
                    let changed = v.changed;
                    last = Some(v);
                    if changed {
                        break;
                    }
                }
            }
        }
        last
    }

    /// Shared result shape for act()/act_at(): honest `verified` signal plus a
    /// warning string the calling agent can surface instead of blindly retrying.
    fn act_result_json(
        name: serde_json::Value,
        rect_json: serde_json::Value,
        verification: Option<crate::engine::capture::Verification>,
        focus_confirmed: bool,
    ) -> serde_json::Value {
        let verified = verification.as_ref().map(|v| v.changed);
        let verification_json = verification
            .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
            .unwrap_or(serde_json::Value::Null);
        let mut out = serde_json::json!({
            "ok": true,
            "name": name,
            "rect": rect_json,
            "verified": verified,
            "focus_confirmed": focus_confirmed,
            "verification": verification_json,
        });
        if verified == Some(false) {
            out["warning"] = serde_json::Value::String(
                "action dispatched but no screen change detected within 240ms; verify with ghost_see before retrying".into(),
            );
        } else if !focus_confirmed {
            out["warning"] = serde_json::Value::String(
                "target window foreground could not be confirmed; input may have landed elsewhere".into(),
            );
        }
        out
    }

    /// Compile a JSON intent and run it through the FsmExecutor, dispatching ops against
    /// this session. See `ghost-intent::compiler` for intent schema.
    pub async fn execute_intent(&self, json: &str) -> Result<IntentResult> {
        crate::error::ensure_not_stopped()?;
        let intent: CompiledIntent = IntentCompiler::compile(json).map_err(GhostError::from)?;
        let dispatcher = SessionOpsDispatcher { session: self };
        let executor = FsmExecutor::new(&dispatcher);
        Ok(executor.run(&intent).await)
    }
}

/// Bridges `OpsDispatcher` to session primitives. Each `Op` maps to a session method.
struct SessionOpsDispatcher<'a> {
    session: &'a GhostSession,
}

#[async_trait]
impl<'a> OpsDispatcher for SessionOpsDispatcher<'a> {
    async fn dispatch(&self, op: &Op, _state: &mut IntentState) -> std::result::Result<(), IntentError> {
        match op {
            Op::Click { target } => {
                let el = self.session.find(By::Name(target.clone())).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
                el.click().map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::Type { target, text } => {
                let el = self.session.find(By::Name(target.clone())).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
                el.type_text(text).map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::Press { key } => {
                self.session.press(key).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::Hotkey { modifiers, key } => {
                let mods: Vec<&str> = modifiers.iter().map(|s| s.as_str()).collect();
                self.session.hotkey(&mods, key).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::WaitForText { text, appears, timeout_ms } => {
                let start = std::time::Instant::now();
                let deadline = Duration::from_millis(*timeout_ms);
                let bus = EventBus::global();
                let mut last_seq = bus.seq();
                loop {
                    let probe = self.session.tree.find_by_name_fast(text)
                        .map_err(|e| IntentError::OpFailed(e.to_string()))?;
                    let found = probe.is_some();
                    if found == *appears { break; }
                    if start.elapsed() >= deadline {
                        return Err(IntentError::OpFailed(format!("wait_for_text:{text}")));
                    }
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    let backoff = if elapsed_ms < 500 { 25 }
                                  else if elapsed_ms < 2000 { 75 }
                                  else { 150 };
                    if let Ok(s) = bus.wait_for_change(last_seq, backoff).await { last_seq = s; }
                }
            }
            Op::WaitUntil { condition, timeout_ms } => {
                self.session.wait_until(condition.clone(), *timeout_ms, 50).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::WaitForIdle { stable_frames, timeout_ms } => {
                self.session.wait_for_idle(None, *stable_frames, *timeout_ms).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::Navigate { url } => {
                let target_name = {
                    let windows = self.session.list_windows().await
                        .map_err(|e| IntentError::OpFailed(e.to_string()))?;
                    windows.iter()
                        .find(|w| w.name.contains("Edge") || w.name.contains("Chrome") || w.name.contains("Firefox"))
                        .map(|w| w.name.clone())
                        .ok_or_else(|| IntentError::OpFailed("no browser window".into()))?
                };
                self.session.navigate_and_wait(&target_name, url, 10_000).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::FocusWindow { name } => {
                self.session.focus_window(name).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
            Op::Screenshot => {
                self.session.screenshot(Region::full()).await
                    .map_err(|e| IntentError::OpFailed(e.to_string()))?;
            }
        }
        Ok(())
    }
}

/// `wait_for_element` and `click_and_wait_for_text`: a window-scoped lookup
/// failed and the window itself has gone. The element went with it, so a wait for it to vanish is satisfied; a
/// wait for it to appear is not.
fn closed_window_is_vanished(appears: bool, window_gone: bool) -> bool {
    !appears && window_gone
}

/// Whether `hwnd` no longer names a window. `GetWindowThreadProcessId` gives
/// no process for a destroyed handle. Other platforms cannot tell here, so a
/// failed lookup stays an error there.
#[cfg(windows)]
fn window_gone(hwnd: isize) -> bool {
    crate::engine::system::window_pid(hwnd) == 0
}

#[cfg(not(windows))]
fn window_gone(_hwnd: isize) -> bool {
    false
}

/// Run `fut` as its own task and wait for it. A tool deadline or
/// notifications/cancelled aborts the tool's task at whatever await it is
/// parked on; work that must finish (handing the foreground back) runs here,
/// so the abort cuts only the wait for it. A panic inside is re-raised.
async fn run_to_completion<T: Send + 'static>(fut: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    match tokio::spawn(fut).await {
        Ok(v) => Some(v),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

/// Runs its closure when dropped, including when the future that owns it is
/// dropped mid-await by an abort.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// `paste_text`'s clipboard steps, with the clipboard and the paste passed in
/// so a test can use a fake. The restore of the saved clipboard is a drop
/// guard: it runs on return, on error, and when the future is dropped at
/// either settle (an aborted call never leaves automation text on the human's
/// clipboard). Nothing saved (empty or non-text clipboard): nothing restored.
async fn paste_via_clipboard(
    text: &str,
    get: impl FnOnce() -> Option<String>,
    set: impl FnOnce(&str) -> Result<()>,
    restore: impl FnOnce(&str),
    paste: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let saved = get();
    let _restore = OnDrop(Some(move || {
        if let Some(prev) = saved {
            restore(&prev);
        }
    }));
    set(text)?;
    // Small settle so the clipboard write is visible to the target app.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let result = paste.await;
    // Let the paste consume the clipboard before it is overwritten back.
    tokio::time::sleep(Duration::from_millis(40)).await;
    result
}

/// Watch for the foreground moving from `fg_before` to a window `is_targets`
/// accepts, for up to `settle_ms`, and answer that window. The foreground is
/// checked at once and then every 20 ms, and every check comes before the
/// deadline test, so a theft is still seen when a sleep overshoots.
async fn wait_for_theft(
    fg_before: isize,
    settle_ms: u64,
    is_targets: impl Fn(isize) -> bool,
    foreground: impl Fn() -> isize,
) -> Option<isize> {
    let deadline = std::time::Instant::now() + Duration::from_millis(settle_ms);
    loop {
        let now = foreground();
        if now != fg_before && is_targets(now) {
            return Some(now);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(test)]
mod shortcut_modifier_tests {
    use super::SHORTCUT_MODIFIER;

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_paste_and_address_bar_use_command() {
        assert_eq!(SHORTCUT_MODIFIER, "Cmd");
        assert_eq!(crate::engine::input::keyboard::name_to_vk(SHORTCUT_MODIFIER).map(|k| k.0), Some(0x37));
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn other_platforms_paste_and_address_bar_use_ctrl() {
        assert_eq!(SHORTCUT_MODIFIER, "Ctrl");
    }
}

#[cfg(test)]
mod theft_watch_tests {
    //! `ghost_key` in the background: the key path's own watch is 0 ms when the
    //! MCP guard (100 ms) follows. These pin that the split still catches a
    //! theft at either moment, and that the key path's check adds no wait.
    use super::wait_for_theft;
    use std::time::{Duration, Instant};

    const HUMAN: isize = 1;
    const TARGET: isize = 2;

    /// The foreground as the target thread would leave it: the human's window
    /// until `steal_after`, the target's after.
    fn stolen_after(start: Instant, steal_after: Option<Duration>) -> impl Fn() -> isize {
        move || match steal_after {
            Some(d) if start.elapsed() >= d => TARGET,
            _ => HUMAN,
        }
    }

    #[tokio::test]
    async fn a_theft_already_visible_is_caught_by_the_key_paths_zero_ms_check() {
        let fg = stolen_after(Instant::now(), Some(Duration::ZERO));
        assert_eq!(wait_for_theft(HUMAN, 0, |h| h == TARGET, fg).await, Some(TARGET));
    }

    #[tokio::test]
    async fn a_theft_after_the_key_returns_is_caught_by_the_following_guard() {
        let start = Instant::now();
        let fg = stolen_after(start, Some(Duration::from_millis(40)));
        assert_eq!(wait_for_theft(HUMAN, 0, |h| h == TARGET, &fg).await, None, "nothing yet at 0 ms");
        assert_eq!(wait_for_theft(HUMAN, 100, |h| h == TARGET, &fg).await, Some(TARGET));
    }

    #[tokio::test]
    async fn a_zero_settle_checks_once_and_does_not_wait() {
        let fg = stolen_after(Instant::now(), None);
        let start = Instant::now();
        assert_eq!(wait_for_theft(HUMAN, 0, |h| h == TARGET, fg).await, None);
        assert!(start.elapsed() < Duration::from_millis(40), "took {:?}", start.elapsed());
    }
}

#[cfg(test)]
mod act_result_tests {
    use super::GhostSession;
    use crate::engine::capture::Verification;
    use serde_json::json;

    fn v(changed: bool, fg: bool) -> Verification {
        Verification { changed, delta_score: if changed { 1.0 } else { 0.0 }, foreground_ok: fg }
    }

    #[test]
    fn verified_action_has_no_warning() {
        let out = GhostSession::act_result_json(json!("OK"), json!(null), Some(v(true, true)), true);
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["verified"], json!(true));
        assert_eq!(out["focus_confirmed"], json!(true));
        assert!(out.get("warning").is_none());
    }

    #[test]
    fn unverified_action_carries_warning_not_silent_success() {
        let out = GhostSession::act_result_json(json!("OK"), json!(null), Some(v(false, true)), true);
        assert_eq!(out["verified"], json!(false));
        let w = out["warning"].as_str().unwrap();
        assert!(w.contains("no screen change"), "warning: {w}");
    }

    #[test]
    fn unconfirmed_focus_carries_warning() {
        let out = GhostSession::act_result_json(json!("OK"), json!(null), Some(v(true, true)), false);
        assert_eq!(out["verified"], json!(true));
        let w = out["warning"].as_str().unwrap();
        assert!(w.contains("foreground"), "warning: {w}");
    }

    #[test]
    fn missing_verification_reports_null_not_true() {
        let out = GhostSession::act_result_json(json!("OK"), json!(null), None, true);
        assert!(out["verified"].is_null());
    }
}

#[cfg(test)]
mod typed_back_tests {
    //! A foreground type read back from the field: a swallowed write is not
    //! verified, and a secure field's bullets are counted, never judged as text.
    use super::{keys_only_insert, secure_typed_verdict, typed_verdict};
    use crate::engine::input::readback::judge_typed;

    /// Return submits a chat box and Tab leaves the field, so such text is not typed as keys.
    #[test]
    fn text_with_a_line_break_or_a_tab_is_not_typed_as_keys() {
        assert!(keys_only_insert("Dummy-Pass-123! \u{65e5}\u{672c} \u{1f600}"));
        for text in ["one\ntwo", "one\r\ntwo", "one\rtwo", "trailing\n", "a\tb"] {
            assert!(!keys_only_insert(text), "{text:?}");
        }
    }

    #[test]
    fn a_swallowed_write_reads_back_unverified() {
        // The field took the write without error and still holds what it held.
        let (verified, note) = typed_verdict(judge_typed("", "", "Dummy-Pass-123!", true));
        assert_eq!(verified, Some(false));
        assert!(note.unwrap().contains("did not land"));
        assert_eq!(typed_verdict(judge_typed("old", "Dummy", "Dummy", true)).0, Some(true));
    }

    #[test]
    fn a_secure_field_with_the_typed_count_is_unverified_not_failed() {
        // One bullet per UTF-16 unit: 15 for the ASCII text, 24 for the emoji and CJK one.
        let (verified, note) = secure_typed_verdict("", &"\u{2022}".repeat(15), "Dummy-Pass-123!");
        assert_eq!(verified, None);
        assert!(note.contains("15 characters are present, matching the 15 typed"), "{note}");
        let (verified, _) = secure_typed_verdict("", &"\u{f79a}".repeat(24), "p\u{e4}ssw\u{f6}rd \u{65e5}\u{672c}\u{8a9e} \u{1f600} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}");
        assert_eq!(verified, None);
    }

    #[test]
    fn a_secure_field_with_the_wrong_count_is_not_verified() {
        assert_eq!(secure_typed_verdict("", "", "abc").0, Some(false));
        let (verified, note) = secure_typed_verdict("", "\u{2022}\u{2022}", "abc");
        assert_eq!(verified, Some(false));
        assert!(note.contains("2 characters are present but 3 were typed"), "{note}");
        // A count that did not change cannot tell the write from the old value.
        let (verified, note) = secure_typed_verdict("\u{2022}\u{2022}\u{2022}", "\u{2022}\u{2022}\u{2022}", "abc");
        assert_eq!(verified, None);
        assert!(note.contains("cannot tell the write from the old value"), "{note}");
    }
}

#[cfg(test)]
mod pick_window_tests {
    use super::{pick_window, PickMiss, WindowInfo};

    fn win(name: &str, hwnd: isize, state: &'static str) -> WindowInfo {
        WindowInfo { name: name.into(), pid: 1, focused: false, hwnd, state }
    }

    #[test]
    fn the_resolved_handle_wins_over_an_earlier_title_match() {
        // The decoy is first in z-order and its title contains the target's.
        let ws = [win("Ghost Key Bed 2", 20, "normal"), win("Ghost Key Bed", 10, "normal")];
        assert_eq!(pick_window(&ws, "Ghost Key Bed", Some(10)).map(|w| w.hwnd), Ok(10));
    }

    #[test]
    fn without_a_handle_the_first_title_match_is_used_as_before() {
        let ws = [win("Ghost Key Bed 2", 20, "normal"), win("Ghost Key Bed", 10, "normal")];
        assert_eq!(pick_window(&ws, "Ghost Key Bed", None).map(|w| w.hwnd), Ok(20));
    }

    #[test]
    fn a_resolved_window_that_closed_is_an_error_not_the_decoy() {
        // The target (10) closed; the decoy whose title contains it is still up.
        let ws = [win("Ghost Key Bed 2", 20, "normal")];
        assert_eq!(pick_window(&ws, "Ghost Key Bed", Some(10)).map(|w| w.hwnd), Err(PickMiss::HintGone));
    }

    #[test]
    fn a_resolved_window_that_is_minimised_is_an_error_not_another_match() {
        let ws = [win("Notes", 10, "minimized"), win("Notes", 11, "normal")];
        assert_eq!(pick_window(&ws, "notes", Some(10)).map(|w| w.hwnd), Err(PickMiss::HintMinimized));
    }

    #[test]
    fn without_a_handle_minimised_windows_are_skipped_and_nothing_matching_is_an_error() {
        let ws = [win("Notes", 10, "minimized"), win("Notes", 11, "normal")];
        assert_eq!(pick_window(&ws, "notes", None).map(|w| w.hwnd), Ok(11));
        assert_eq!(pick_window(&[win("Other", 10, "normal")], "Notes", None).map(|w| w.hwnd), Err(PickMiss::NoTitleMatch));
    }
}

#[cfg(test)]
mod read_scope_tests {
    use super::{read_scope, ReadScope};

    #[test]
    fn the_resolved_handle_is_read_when_the_engine_can() {
        assert_eq!(read_scope(Some("Ghost Read Bed"), Some(10), true), ReadScope::Handle(10));
        assert_eq!(read_scope(None, Some(10), true), ReadScope::Handle(10));
    }

    #[test]
    fn without_a_handle_or_handle_reads_the_title_is_used() {
        assert_eq!(read_scope(Some("Notes"), None, true), ReadScope::Title("Notes"));
        assert_eq!(read_scope(Some("Notes"), Some(10), false), ReadScope::Title("Notes"));
    }

    #[test]
    fn nothing_given_reads_the_foreground_scope() {
        assert_eq!(read_scope(None, None, true), ReadScope::Foreground);
        assert_eq!(read_scope(None, Some(10), false), ReadScope::Foreground);
    }
}

#[cfg(test)]
mod cover_tests {
    use super::{cover_allowed, Cover};

    fn cover(hwnd: isize, pid: u32, owners: &[isize]) -> Cover {
        Cover { hwnd, pid, owners: owners.to_vec(), launched_by_ghost: false, target: 10, target_pid: 100 }
    }

    #[test]
    fn the_target_itself_is_allowed() {
        assert!(cover_allowed(&cover(10, 100, &[])));
    }

    #[test]
    fn another_window_of_the_targets_process_is_allowed() {
        assert!(cover_allowed(&cover(11, 100, &[])));
    }

    #[test]
    fn a_window_the_target_owns_is_allowed_even_from_another_process() {
        // e.g. a shell-hosted dropdown owned by the target window
        assert!(cover_allowed(&cover(12, 200, &[10])));
        assert!(cover_allowed(&cover(12, 200, &[13, 10])));
    }

    #[test]
    fn a_window_of_a_process_ghost_launched_is_allowed() {
        let mut c = cover(20, 300, &[]);
        c.launched_by_ghost = true;
        assert!(cover_allowed(&c));
    }

    #[test]
    fn someone_elses_window_over_the_target_is_refused() {
        assert!(!cover_allowed(&cover(20, 300, &[])));
        assert!(!cover_allowed(&cover(20, 300, &[21])));
    }

    #[test]
    fn an_unknown_pid_never_matches_the_target_by_accident() {
        let mut c = cover(20, 0, &[]);
        c.target_pid = 0;
        assert!(!cover_allowed(&c));
    }
}

#[cfg(test)]
mod invoke_fallback_tests {
    use super::invoke_fallback_due;

    #[test]
    fn a_click_delivered_to_a_child_control_is_never_invoked_again() {
        assert!(!invoke_fallback_due(false, Some(false)));
        assert!(!invoke_fallback_due(false, None));
        assert!(!invoke_fallback_due(false, Some(true)));
    }

    #[test]
    fn windowless_content_with_no_observed_effect_falls_back_to_invoke() {
        assert!(invoke_fallback_due(true, Some(false)));
        assert!(invoke_fallback_due(true, None));
    }

    #[test]
    fn an_observed_effect_is_never_followed_by_invoke() {
        assert!(!invoke_fallback_due(true, Some(true)));
    }
}

#[cfg(test)]
mod refusal_kind_tests {
    use super::{cover_refusal, GhostError, PickMiss};

    #[test]
    fn a_covered_point_is_an_element_not_interactable_error() {
        let e = cover_refusal(5, 6, "Cover", 42, "Target");
        assert!(matches!(e, GhostError::ElementNotInteractable { .. }), "{e}");
        let m = e.to_string();
        assert!(m.starts_with("Element not interactable"), "{m}");
        assert!(m.contains("'Cover' (pid 42)") && m.contains("nothing was sent"), "{m}");
    }

    #[test]
    fn a_closed_resolved_window_is_process_not_found_and_minimised_is_not_interactable() {
        assert!(matches!(PickMiss::HintGone.explain("ghost_key", "Bed"), GhostError::ProcessNotFound { .. }));
        assert!(matches!(PickMiss::HintMinimized.explain("ghost_key", "Bed"), GhostError::ElementNotInteractable { .. }));
    }
}

/// The session's clipboard writer checks the stop before it writes. Read from
/// the source, not called: a test that called it would write to the human's
/// real clipboard if the gate ever regressed.
#[cfg(test)]
mod clipboard_gate_tests {
    #[test]
    fn set_clipboard_checks_the_stop_before_writing() {
        let src = include_str!("session.rs");
        let start = src.find("pub async fn set_clipboard(").expect("set_clipboard");
        let body = &src[start..start + src[start..].find("\n    }").expect("end")];
        let gate = body.find("ensure_not_stopped()?").expect("no stop gate in set_clipboard");
        let write = body.find("core_set_clipboard(").expect("no write in set_clipboard");
        assert!(gate < write, "the stop gate must come before the write:\n{body}");
    }
}

/// An abort (tool deadline, notifications/cancelled) drops the tool's future at
/// whatever await it is parked on. These pin that the clipboard restore and the
/// foreground hand-back still run. A fake clipboard only: never the real one.
#[cfg(test)]
mod abort_cleanup_tests {
    use super::{paste_via_clipboard, run_to_completion};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Log = Arc<Mutex<Vec<String>>>;

    fn fake_paste(log: &Log, saved: Option<&str>) -> impl std::future::Future<Output = crate::error::Result<()>> + Send {
        let (g, s, r, p) = (log.clone(), log.clone(), log.clone(), log.clone());
        let saved = saved.map(str::to_string);
        async move {
            paste_via_clipboard(
                "automation text",
                move || {
                    g.lock().unwrap().push("get".into());
                    saved
                },
                move |t: &str| {
                    s.lock().unwrap().push(format!("set {t}"));
                    Ok(())
                },
                move |t: &str| r.lock().unwrap().push(format!("restore {t}")),
                async move {
                    p.lock().unwrap().push("ctrl+v".into());
                    Ok(())
                },
            )
            .await
        }
    }

    #[tokio::test]
    async fn an_abort_mid_paste_still_restores_the_clipboard() {
        let log: Log = Arc::default();
        // Poll once, so the future parks in the 20 ms settle after the
        // clipboard was set, then drop it. A 5 ms `timeout` raced the settle:
        // on a slow Windows runner the thread overslept both deadlines, the
        // inner future ran on to ctrl+v before the timeout fired, and the
        // test failed although the code was right.
        use std::future::Future;
        let mut paste = Box::pin(fake_paste(&log, Some("human text")));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(paste.as_mut().poll(&mut cx).is_pending(), "the fake paste should park in the settle");
        drop(paste);
        assert_eq!(*log.lock().unwrap(), ["get", "set automation text", "restore human text"]);
    }

    #[tokio::test]
    async fn a_completed_paste_restores_exactly_once() {
        let log: Log = Arc::default();
        fake_paste(&log, Some("human text")).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["get", "set automation text", "ctrl+v", "restore human text"]);
        // Nothing saved (empty or non-text clipboard): nothing to restore.
        let log: Log = Arc::default();
        fake_paste(&log, None).await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["get", "set automation text", "ctrl+v"]);
    }

    #[tokio::test]
    async fn work_run_to_completion_survives_its_caller_being_dropped() {
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        let caller = run_to_completion(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            d.store(true, Ordering::SeqCst);
        });
        assert!(tokio::time::timeout(Duration::from_millis(5), caller).await.is_err());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(done.load(Ordering::SeqCst), "the hand-back was cut by the abort");
    }

    #[test]
    fn the_foreground_hand_back_runs_to_completion() {
        let src = include_str!("session.rs");
        let start = src.find("pub async fn foreground_guard_end_within(").expect("guard");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert!(
            body.contains("run_to_completion(Self::foreground_hand_back("),
            "the hand-back is not abort-proof:\n{body}"
        );
        let start = src.find("async fn foreground_hand_back(").expect("hand-back fn");
        let hand_back = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert!(hand_back.contains("ensure_foreground("), "{hand_back}");
    }

    #[test]
    fn paste_text_goes_through_the_restoring_helper() {
        let src = include_str!("session.rs");
        let start = src.find("pub async fn paste_text(").expect("paste_text");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert!(body.contains("paste_via_clipboard("), "{body}");
    }
}

/// Wiring of round-1 fixes that are otherwise only tested through pure
/// helpers. Read from the source: exercising them needs the real desktop.
#[cfg(test)]
mod wiring_tests {
    fn method<'a>(src: &'a str, sig: &str) -> &'a str {
        let start = src.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
        &src[start..start + src[start..].find("\n    }\n").expect("end of method")]
    }

    /// C2: WM_SETTEXT on a label or button rewrites its caption, which then
    /// reads back as typed text. The text-control gate must precede it.
    #[test]
    fn act_background_type_gates_wm_settext_on_a_text_control() {
        let src = include_str!("session.rs");
        let act = method(src, "pub async fn act_background(");
        let ty = &act[act.find("\"type\" => {").expect("type arm")..];
        let gate = ty.find("!settext_ok(ctrl_hwnd, ").expect("no text-control gate in act_background type");
        let send = ty.find("BackgroundClicker::set_text(ctrl_hwnd, ").expect("no WM_SETTEXT");
        assert!(gate < send, "the gate must come before WM_SETTEXT:\n{ty}");
    }

    #[test]
    fn hidden_act_type_gates_wm_settext_on_a_text_control() {
        let src = include_str!("hidden.rs");
        let act = method(src, "pub async fn hidden_act(");
        let ty = &act[act.find("\"type\" => {").expect("type arm")..];
        let gate = ty.find("may_settext(info.ctrl, ").expect("no text-control gate in hidden act type");
        let send = ty.find("BackgroundClicker::set_text(info.ctrl, ").expect("no WM_SETTEXT");
        assert!(gate < send, "the gate must come before WM_SETTEXT:\n{ty}");
    }

    /// F1: the waits search only the resolved window, never the whole desktop
    /// (a decoy window's element would satisfy them).
    #[test]
    fn the_waits_search_only_their_window() {
        let src = include_str!("session.rs");
        for sig in [
            "pub async fn wait_for_element(",
            "pub async fn wait_for_value(",
            "pub async fn click_and_wait_for_text(",
        ] {
            let b = method(src, sig);
            assert!(b.contains("hwnd: isize"), "{sig} takes no window");
            // value_target::find_value_element walks only `hwnd` too.
            assert!(
                b.contains("_in_hwnd(") || b.contains("find_value_element(&self.tree, hwnd, "),
                "{sig}: no window-scoped lookup:\n{b}"
            );
            for global in ["find_by_name_fast(", "find_by_role_fast(", "find_by_name(", "find_by_role("] {
                assert!(!b.contains(global), "{sig} searches the whole desktop via {global}:\n{b}");
            }
        }
    }
}

#[cfg(test)]
mod read_back_poll_tests {
    use super::poll_read_back;
    use crate::engine::input::readback::Typed;

    /// Reads `values` in order, then repeats the last one.
    async fn poll(values: &[&str], want: &str) -> Option<Typed> {
        let src: std::collections::VecDeque<String> = values.iter().map(|v| v.to_string()).collect();
        let read = |q: &mut std::collections::VecDeque<String>| {
            if q.len() > 1 { q.pop_front().unwrap_or_default() } else { q.front().cloned().unwrap_or_default() }
        };
        poll_read_back(src, read, "", want, true).await.1
    }

    #[tokio::test]
    async fn a_partial_value_that_holds_still_is_not_the_verdict() {
        // Chromium's AX tree can show "he" of "hello" for a while before the
        // whole text arrives; the poll must keep going to the deadline.
        assert_eq!(poll(&["he", "he", "he", "he", "hello"], "hello").await, Some(Typed::Landed));
    }

    #[tokio::test]
    async fn a_reformatted_value_that_holds_still_ends_the_poll_early() {
        let start = std::time::Instant::now();
        assert_eq!(poll(&["Hello"], "hello").await, Some(Typed::Reformatted));
        assert!(start.elapsed() < std::time::Duration::from_millis(400), "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn a_value_that_stays_partial_is_changed_at_the_deadline() {
        assert_eq!(poll(&["he"], "hello").await, Some(Typed::Changed));
    }
}

#[cfg(test)]
mod wait_vanish_tests {
    use super::closed_window_is_vanished;

    #[test]
    fn a_closed_target_window_satisfies_a_wait_for_it_to_go() {
        // Waiting for a "Saving..." dialog to go away: the dialog closing IS
        // the element vanishing.
        assert!(closed_window_is_vanished(false, true));
        // Waiting for something to appear in a window that closed: an error.
        assert!(!closed_window_is_vanished(true, true));
        // The window is still there: the lookup error is real.
        assert!(!closed_window_is_vanished(false, false));
        assert!(!closed_window_is_vanished(true, false));
    }

    #[test]
    fn wait_for_element_checks_the_window_before_failing_the_lookup() {
        let src = include_str!("session.rs");
        let start = src.find("pub async fn wait_for_element(").expect("wait_for_element");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert!(body.contains("closed_window_is_vanished(appears, window_gone(hwnd))"), "{body}");
        assert!(!body.contains("find_in_hwnd(hwnd, &by, \"wait_for_element\")?"), "a failed lookup still errors out first:\n{body}");
    }

    #[test]
    fn click_and_wait_for_text_checks_the_window_before_failing_the_probe() {
        // Clicking Save in a dialog that closes: wait for=text appears=false
        // must succeed once the window is gone, not fail the lookup.
        let src = include_str!("session.rs");
        let start = src.find("pub async fn click_and_wait_for_text(").expect("click_and_wait_for_text");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert!(body.contains("closed_window_is_vanished(appears, window_gone(hwnd))"), "{body}");
        assert!(!body.contains(".map_err(GhostError::Core)?;\n            let found"), "a failed probe still errors out first:\n{body}");
    }
}

#[cfg(test)]
mod type_ladder_tests {
    use super::posted_keys_may_follow;
    use crate::engine::input::readback::Typed;

    #[test]
    fn posted_keys_follow_only_an_unchanged_field() {
        assert!(posted_keys_may_follow(None));
        assert!(posted_keys_may_follow(Some(Typed::Unchanged)));
        // A field that reformatted ("12" -> "$12.00") or took part of the
        // text must not get the characters again ("$1212").
        assert!(!posted_keys_may_follow(Some(Typed::Reformatted)));
        assert!(!posted_keys_may_follow(Some(Typed::Changed)));
        assert!(!posted_keys_may_follow(Some(Typed::Landed)));
    }

    #[test]
    fn the_background_type_rung_is_gated_by_the_ladder_rule() {
        let src = include_str!("session.rs");
        let gate = src.find("if !via_message && posted_keys_may_follow(").expect("posted-keys rung is not gated");
        let send = src[gate..].find("send_char(").expect("no posted keys after the gate");
        assert!(send < 2000, "the gate must guard the posted-keys dispatch");
    }
}
