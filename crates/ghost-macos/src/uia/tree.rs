//! Element search and window management, over the macOS Accessibility API.
//!
//! Windows come from each GUI app's `AXWindows`, elements from a bounded
//! pre-order walk of `AXChildren`. When `AXWindows` is empty but the window
//! server shows an on-screen window, the list says so instead of pretending
//! the app has none (see [`super::ax::gather_windows`]). A process without the
//! Accessibility grant gets the OS's own error (`kAXErrorAPIDisabled`, see
//! [`super::ax::ax_error`]), not an empty result that would read as "searched,
//! found nothing".
//! `UiaTree::new()` makes no AX call (it makes none on Windows either), so
//! `GhostSession::new()` succeeds without the grant and `ghost_shell` and the
//! CDP browser tools keep working.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::ax::{self, Ax};
use super::element::{ElementDescriptor, UiaElement, INTERACTIVE_ROLES};
use crate::error::CoreError;

/// Roles that are acceptable substitutes when no exact match exists. Pure
/// data -- identical to the Windows/Linux tables.
pub fn role_alias_matches(searched: &str, el_role: &str) -> bool {
    match searched {
        "tab" => el_role == "tabitem",
        "list" => el_role == "listitem",
        "edit" => el_role == "document",
        _ => false,
    }
}

/// Upper bound on elements visited per window walk, so a pathological tree
/// (a web area, a huge table) cannot hang a call.
const WALK_CAP: usize = 6000;

fn system_wide() -> Result<Ax, CoreError> {
    Ax::system_wide().ok_or_else(|| CoreError::Desktop("AXUIElementCreateSystemWide returned null".into()))
}

fn title_of(w: &Ax) -> String {
    w.string_attr("AXTitle").unwrap_or_default()
}

/// Every window of every GUI app, front-to-back, with its handle.
fn windows_all() -> Result<Vec<(Ax, isize)>, CoreError> {
    let ws = ax::all_windows().map_err(|e| ax::ax_error(e, "list windows (AXWindows)"))?;
    Ok(ws
        .into_iter()
        .map(|w| {
            let h = ax::intern_window(&w);
            (w, h)
        })
        .collect())
}

fn windows_named(name: Option<&str>) -> Result<Vec<(Ax, isize)>, CoreError> {
    let all = windows_all()?;
    Ok(match name {
        None => all,
        Some(n) => {
            let n = n.to_lowercase();
            all.into_iter().filter(|(w, _)| title_of(w).to_lowercase().contains(&n)).collect()
        }
    })
}

fn role_matches(searched: &str, el: &UiaElement) -> bool {
    let want = searched.to_lowercase();
    let have = el.role_name();
    have == want || role_alias_matches(&want, have)
}

/// How long to wait for a Chromium or Electron app to build its web tree after
/// being asked to. Measured on Chrome 145: the web area appeared 2.0-2.2 s
/// after the request.
const WEB_TREE_WAIT: Duration = Duration::from_secs(3);

/// Pids already asked for a web tree: each is asked once, hit or miss.
static WEB_TREE_ASKED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Whether the app at `exe` is Chromium or Electron, from its bundle layout:
/// Chrome, Edge and Brave carry `Frameworks/<executable> Framework.framework`,
/// Electron apps `Frameworks/Electron Framework.framework`, and CEF apps
/// `Frameworks/Chromium Embedded Framework.framework`. Only these hold their
/// accessibility tree back until a client asks, so no other app is touched.
fn is_chromium_app(exe: &Path, exists: impl Fn(&Path) -> bool) -> bool {
    let (Some(name), Some(macos_dir)) = (exe.file_name().and_then(|n| n.to_str()), exe.parent()) else { return false };
    let Some(frameworks) = macos_dir.parent().map(|contents| contents.join("Frameworks")) else { return false };
    [format!("{name} Framework.framework"), "Electron Framework.framework".into(), "Chromium Embedded Framework.framework".into()]
        .iter()
        .any(|f| exists(&frameworks.join(f)))
}

fn has_web_area(w: &Ax) -> bool {
    let mut found = false;
    ax::walk(w, 400, |node, _| {
        found = node.string_attr("AXRole").as_deref() == Some("AXWebArea");
        !found
    });
    found
}

/// Make a Chromium or Electron window's page content visible to a search.
///
/// Their accessibility tree holds the browser chrome only (54 nodes, no web
/// area) until a client sets `AXEnhancedUserInterface` on the app, and then
/// the page appears about 2 s later. `AXManualAccessibility` is the same switch
/// for Electron; Chrome rejects it with `kAXErrorAttributeUnsupported` and the
/// set of `AXEnhancedUserInterface` itself returns `kAXErrorNotImplemented`
/// yet takes effect, so no result is checked. Runs once per pid, only for an
/// app that is Chromium or Electron and whose window has no web area, and it
/// blocks up to [`WEB_TREE_WAIT`] for the area. Returns whether it asked.
fn enable_web_tree(w: &Ax) -> bool {
    let Some(pid) = w.pid() else { return false };
    {
        let mut asked = WEB_TREE_ASKED.lock().unwrap();
        if asked.contains(&pid) {
            return false;
        }
        asked.push(pid);
    }
    if !crate::permissions::pid_path(pid as i32).is_some_and(|exe| is_chromium_app(Path::new(&exe), Path::exists)) || has_web_area(w) {
        return false;
    }
    let Some(app) = Ax::app(pid as i32) else { return false };
    let _ = app.set_bool("AXManualAccessibility", true);
    let _ = app.set_bool("AXEnhancedUserInterface", true);
    let t0 = Instant::now();
    while t0.elapsed() < WEB_TREE_WAIT && !has_web_area(w) {
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// One pass over `windows`: up to `cap` elements for which `pred` holds.
fn walk_windows(windows: &[(Ax, isize)], cap: usize, pred: &mut impl FnMut(&UiaElement) -> bool) -> Vec<UiaElement> {
    let mut out = Vec::new();
    for (w, h) in windows {
        ax::walk(w, WALK_CAP, |node, _| {
            let el = UiaElement::from_ax(node.clone(), *h);
            if pred(&el) {
                out.push(el);
            }
            out.len() < cap
        });
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// Walk `windows`, collecting up to `cap` elements for which `pred` holds. A
/// search that finds nothing in a Chromium or Electron window asks it for its
/// web tree (see [`enable_web_tree`]) and searches once more.
fn collect(windows: &[(Ax, isize)], cap: usize, mut pred: impl FnMut(&UiaElement) -> bool) -> Vec<UiaElement> {
    let out = walk_windows(windows, cap, &mut pred);
    if out.is_empty() && windows.iter().any(|(w, _)| enable_web_tree(w)) {
        return walk_windows(windows, cap, &mut pred);
    }
    out
}

/// Best of several name matches: an exact (case-insensitive) match beats a
/// substring match, and among equals an interactive control beats a label --
/// a form's "Invoice" caption must not shadow its "Invoice" field. `label`
/// gives an item's (name, role), so the ranking is testable without AX.
fn pick_by_name<T>(hits: Vec<T>, name: &str, label: impl Fn(&T) -> (String, String)) -> Option<T> {
    let want = name.to_lowercase();
    hits.into_iter()
        .map(|e| {
            let (n, role) = label(&e);
            let rank = (n.to_lowercase() != want, !INTERACTIVE_ROLES.contains(&role.as_str()));
            (rank, e)
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, e)| e)
}

fn find_name(windows: &[(Ax, isize)], name: &str) -> Option<UiaElement> {
    let want = name.to_lowercase();
    let hits = collect(windows, 64, |e| e.name().to_lowercase().contains(&want));
    pick_by_name(hits, name, |e| (e.name(), e.role_name().to_string()))
}

/// The windows a lookup that names no window may search: the frontmost app's
/// focused window, and nothing else. There is deliberately no fallback to
/// every app's windows: a substring hit there (another app's "7" or
/// "Approve") would be pressed instead of failing, which is the
/// act-on-the-wrong-app hazard. A caller that means another window names it
/// (`*_in_hwnd`). No focused window means nothing to search.
fn unscoped_scope<W>(focused: Option<W>) -> Vec<W> {
    focused.into_iter().collect()
}

fn find_role(windows: &[(Ax, isize)], role: &str) -> Option<UiaElement> {
    collect(windows, 1, |e| role_matches(role, e)).into_iter().next()
}

/// The search scope of a lookup that names no window (see [`unscoped_scope`]).
/// A failed focus query (no Accessibility grant) is an error, not an empty
/// scope that would read as "searched, found nothing".
fn focused_windows() -> Result<Vec<(Ax, isize)>, CoreError> {
    let focused = ax::focused_window().map_err(|e| ax::ax_error(e, "AXFocusedWindow"))?;
    Ok(unscoped_scope(focused.map(|w| {
        let h = ax::intern_window(&w);
        (w, h)
    })))
}

fn window_for(hwnd: isize) -> Result<Vec<(Ax, isize)>, CoreError> {
    ax::resolve_window(hwnd).map(|w| vec![(w, hwnd)]).ok_or(CoreError::WindowGone)
}

fn describe(windows: &[(Ax, isize)]) -> Vec<ElementDescriptor> {
    collect(windows, 2000, |e| INTERACTIVE_ROLES.contains(&e.role_name()))
        .iter()
        .map(UiaElement::descriptor)
        .collect()
}

pub struct UiaTree {
    _private: (),
}

impl UiaTree {
    pub fn new() -> Result<Self, CoreError> {
        Ok(Self { _private: () })
    }

    /// Every window of every app. No act path uses this (they use the `_fast`
    /// or `_in_hwnd` lookups); it is kept for API parity with the other engines.
    pub fn find_by_name(&self, name: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_name(&windows_all()?, name))
    }

    /// Every window of every app; see [`Self::find_by_name`].
    pub fn find_by_role(&self, role: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_role(&windows_all()?, role))
    }

    pub fn find_by_name_in_hwnd(&self, hwnd: isize, name: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_name(&window_for(hwnd)?, name))
    }

    pub fn find_by_role_in_hwnd(&self, hwnd: isize, role: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_role(&window_for(hwnd)?, role))
    }

    /// The frontmost app's focused window only, like `ghost-linux`: `None`
    /// when the name is not there, never a hit from another app (see
    /// [`unscoped_scope`]). To act on another window, name it.
    pub fn find_by_name_fast(&self, name: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_name(&focused_windows()?, name))
    }

    /// The focused window only; see [`Self::find_by_name_fast`].
    pub fn find_by_role_fast(&self, role: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_role(&focused_windows()?, role))
    }

    /// The frontmost app's focused window only: what the human is looking at.
    pub fn describe_screen_fast(&self) -> Result<Vec<ElementDescriptor>, CoreError> {
        Ok(describe(&focused_windows()?))
    }

    pub fn describe_screen(&self, window_name: Option<&str>) -> Result<Vec<ElementDescriptor>, CoreError> {
        Ok(describe(&windows_named(window_name)?))
    }

    pub fn find_all_in_hwnd(
        &self,
        hwnd: isize,
        name: Option<&str>,
        role: Option<&str>,
        cap: usize,
    ) -> Result<Vec<UiaElement>, CoreError> {
        let ws = window_for(hwnd)?;
        let want = name.map(str::to_lowercase);
        Ok(collect(&ws, cap, |e| {
            want.as_ref().is_none_or(|n| e.name().to_lowercase().contains(n))
                && role.is_none_or(|r| role_matches(r, e))
        }))
    }

    pub fn collect_text(&self, window_name: Option<&str>, max_chars: usize) -> Result<(String, bool), CoreError> {
        let mut text = String::new();
        for (w, h) in windows_named(window_name)? {
            let mut parts = Vec::new();
            ax::walk(&w, WALK_CAP, |node, _| {
                let el = UiaElement::from_ax(node.clone(), h);
                if matches!(el.role_name(), "text" | "edit" | "document") {
                    let t = el.get_text();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
                true
            });
            for p in parts {
                if text.len() + p.len() + 1 > max_chars {
                    return Ok((text, true));
                }
                text.push_str(&p);
                text.push('\n');
            }
        }
        Ok((text, false))
    }

    pub fn collect_in_hwnd(&self, hwnd: isize, cap: usize) -> Result<Vec<UiaElement>, CoreError> {
        self.find_all_in_hwnd(hwnd, None, None, cap)
    }

    pub fn element_from_point(&self, x: i32, y: i32) -> Result<Option<UiaElement>, CoreError> {
        let sys = system_wide()?;
        let hit = sys
            .element_at(x as f32, y as f32)
            .map_err(|e| ax::ax_error(e, "AXUIElementCopyElementAtPosition"))?;
        Ok(hit.map(|el| {
            let h = el.element_attr("AXWindow").map(|w| ax::intern_window(&w)).unwrap_or(0);
            UiaElement::from_ax(el, h)
        }))
    }
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub name: String,
    pub pid: u32,
    pub focused: bool,
    pub hwnd: isize,
    pub state: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowState {
    Maximize,
    Minimize,
    Restore,
    Close,
}

impl WindowState {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "maximize" => Some(Self::Maximize),
            "minimize" => Some(Self::Minimize),
            "restore" => Some(Self::Restore),
            "close" => Some(Self::Close),
            _ => None,
        }
    }
}

fn window_info(w: &Ax, focused: Option<&Ax>) -> WindowInfo {
    let minimized = w.bool_attr("AXMinimized").unwrap_or(false);
    WindowInfo {
        name: title_of(w),
        pid: w.pid().unwrap_or(0),
        focused: focused.is_some_and(|f| f.same(w)),
        hwnd: ax::intern_window(w),
        state: if minimized { "minimized" } else { "normal" },
    }
}

/// Prefix of a [`list_windows`] row for an app whose window is on screen in
/// `CGWindowListCopyWindowInfo` but which `AXWindows`, `AXMainWindow` and
/// `AXFocusedWindow` did not expose. `hwnd` is 0: there is no element to drive.
pub const UNEXPOSED_WINDOW_PREFIX: &str = "AXWindows returned 0;";

/// The row [`list_windows`] adds for [`UNEXPOSED_WINDOW_PREFIX`].
pub fn unexposed_window_name(pid: i32, on_screen: usize) -> String {
    let noun = if on_screen == 1 { "window" } else { "windows" };
    format!(
        "{UNEXPOSED_WINDOW_PREFIX} pid {pid} has {on_screen} on-screen {noun} (CGWindowListCopyWindowInfo layer 0) that Accessibility did not expose"
    )
}

/// The diagnostic row for `pid`, if this list is flagging an unexposed window.
pub fn unexposed_for_pid(windows: &[WindowInfo], pid: u32) -> Option<&str> {
    windows.iter().find(|w| w.pid == pid && w.name.starts_with(UNEXPOSED_WINDOW_PREFIX)).map(|w| w.name.as_str())
}

fn with_unexposed_windows(mut windows: Vec<WindowInfo>, unexposed: &[(i32, usize)]) -> Vec<WindowInfo> {
    for &(pid, on_screen) in unexposed {
        if pid <= 0 || on_screen == 0 {
            continue;
        }
        windows.push(WindowInfo {
            name: unexposed_window_name(pid, on_screen),
            pid: pid as u32,
            focused: false,
            hwnd: 0,
            state: "normal",
        });
    }
    windows
}

/// Once per process per pid, so a caller that polls does not reprint the same
/// gap on every pass. The row in the returned list is the flag that stays.
fn warn_unexposed(unexposed: &[(i32, usize)]) {
    let mut warned = UNEXPOSED_WARNED.lock().unwrap_or_else(|p| p.into_inner());
    for &(pid, on_screen) in unexposed {
        if pid <= 0 || on_screen == 0 || warned.contains(&pid) {
            continue;
        }
        warned.push(pid);
        eprintln!("ghost-macos: {}", unexposed_window_name(pid, on_screen));
    }
}

static UNEXPOSED_WARNED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

pub fn list_windows() -> Result<Vec<WindowInfo>, CoreError> {
    let focused = ax::focused_window().ok().flatten();
    let gathered = ax::gather_windows().map_err(|e| ax::ax_error(e, "list windows (AXWindows)"))?;
    warn_unexposed(&gathered.unexposed);
    let windows = gathered
        .windows
        .iter()
        .filter(|w| !title_of(w).is_empty())
        .map(|w| window_info(w, focused.as_ref()))
        .collect();
    Ok(with_unexposed_windows(windows, &gathered.unexposed))
}

fn find_window(name: &str) -> Result<Ax, CoreError> {
    let want = name.to_lowercase();
    ax::all_windows()
        .map_err(|e| ax::ax_error(e, "list windows (AXWindows)"))?
        .into_iter()
        .find(|w| title_of(w).to_lowercase().contains(&want))
        .ok_or(CoreError::WindowGone)
}

fn raise(w: &Ax) -> Result<(), CoreError> {
    if let Some(app) = w.pid().and_then(|p| Ax::app(p as i32)) {
        app.set_bool("AXFrontmost", true).map_err(|e| ax::ax_error(e, "set AXFrontmost"))?;
    }
    let _ = w.set_bool("AXMain", true);
    w.perform("AXRaise").map_err(|e| ax::ax_error(e, "AXRaise"))
}

pub fn focus_window(name: &str) -> Result<(), CoreError> {
    raise(&find_window(name)?)
}

fn press_button(w: &Ax, attr: &str) -> Result<(), CoreError> {
    let b = w
        .element_attr(attr)
        .ok_or(CoreError::Unsupported { op: "window button", needs: "a window with an AX zoom/close button" })?;
    b.perform("AXPress").map_err(|e| ax::ax_error(e, "AXPress (window button)"))
}

fn apply_state(w: &Ax, state: WindowState) -> Result<(), CoreError> {
    match state {
        WindowState::Minimize => w.set_bool("AXMinimized", true).map_err(|e| ax::ax_error(e, "set AXMinimized")),
        WindowState::Restore => w.set_bool("AXMinimized", false).map_err(|e| ax::ax_error(e, "clear AXMinimized")),
        WindowState::Maximize => press_button(w, "AXZoomButton"),
        WindowState::Close => press_button(w, "AXCloseButton"),
    }
}

pub fn set_window_state(name: &str, state: WindowState) -> Result<(), CoreError> {
    apply_state(&find_window(name)?, state)
}

/// macOS has no hidden desktop to report; the Linux engine also returns an empty list.
pub fn list_hidden_windows() -> Result<Vec<WindowInfo>, CoreError> {
    Ok(Vec::new())
}

/// Nothing is ever hidden by Ghost on macOS, so there is nothing to restore.
pub fn restore_if_hidden(_hwnd: isize) -> bool {
    false
}

pub fn set_window_state_hwnd(hwnd: isize, state: WindowState) -> Result<(), CoreError> {
    apply_state(&ax::resolve_window(hwnd).ok_or(CoreError::WindowGone)?, state)
}

/// Raise the window and report whether it is now the focused one. `timeout_ms`
/// bounds how long to wait for the window server to agree.
pub fn ensure_foreground(hwnd: isize, timeout_ms: u64) -> Result<bool, CoreError> {
    let w = ax::resolve_window(hwnd).ok_or(CoreError::WindowGone)?;
    raise(&w)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.min(5000));
    loop {
        if ax::focused_window().ok().flatten().is_some_and(|f| f.same(&w)) {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub fn focus_window_under_point(x: i32, y: i32) -> Result<bool, CoreError> {
    let sys = system_wide()?;
    let hit = sys
        .element_at(x as f32, y as f32)
        .map_err(|e| ax::ax_error(e, "AXUIElementCopyElementAtPosition"))?;
    match hit.and_then(|el| el.element_attr("AXWindow")) {
        Some(w) => raise(&w).map(|_| true),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_from_str_parses_all_variants() {
        assert!(matches!(WindowState::from_str("maximize"), Some(WindowState::Maximize)));
        assert!(matches!(WindowState::from_str("close"), Some(WindowState::Close)));
        assert!(WindowState::from_str("invalid").is_none());
    }

    #[test]
    fn only_chromium_and_electron_bundles_are_asked_for_a_web_tree() {
        let has = |dirs: &'static [&'static str]| move |p: &Path| dirs.iter().any(|d| p.to_str() == Some(*d));
        let chrome = Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
        assert!(is_chromium_app(chrome, has(&["/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework"])));
        let electron = Path::new("/Applications/Slack.app/Contents/MacOS/Slack");
        assert!(is_chromium_app(electron, has(&["/Applications/Slack.app/Contents/Frameworks/Electron Framework.framework"])));
        // A native app (Notes, Calculator, an AppKit test app) is never touched.
        assert!(!is_chromium_app(Path::new("/System/Applications/Notes.app/Contents/MacOS/Notes"), |_| false));
        assert!(!is_chromium_app(Path::new("/tmp/ghost-macos-SecureApp"), |_| false));
    }

    #[test]
    fn role_alias_tab_matches_tabitem() {
        assert!(role_alias_matches("tab", "tabitem"));
        assert!(!role_alias_matches("tab", "button"));
    }

    #[test]
    fn uia_tree_constructs_without_any_permission() {
        // GhostSession::new() must succeed on an untrusted process so ghost_shell
        // and the CDP browser tools keep working; the AX grant is only needed
        // once a desktop query actually runs.
        UiaTree::new().expect("UiaTree::new must succeed so GhostSession can construct");
    }

    /// A fake window: its handle and its elements as (name, role).
    struct FakeWindow {
        hwnd: isize,
        elements: Vec<(&'static str, &'static str)>,
    }

    /// The fast lookup's selection over fake windows: scope, substring
    /// candidates, then the ranking, exactly as `find_name` composes them.
    fn fast_pick(focused: Option<&FakeWindow>, name: &str) -> Option<(isize, &'static str, &'static str)> {
        let want = name.to_lowercase();
        let hits: Vec<(isize, &str, &str)> = unscoped_scope(focused)
            .into_iter()
            .flat_map(|w| w.elements.iter().map(move |&(n, r)| (w.hwnd, n, r)))
            .filter(|(_, n, _)| n.to_lowercase().contains(&want))
            .collect();
        pick_by_name(hits, name, |&(_, n, r)| (n.to_string(), r.to_string()))
    }

    /// Regression (review finding 1): the target name is absent from the
    /// focused window but present, even as an exact match, in another app's
    /// window. The lookup must come back empty, never with the other app's
    /// button, because the caller would press it.
    #[test]
    fn an_unscoped_lookup_never_returns_another_apps_button() {
        let front = FakeWindow { hwnd: 1, elements: vec![("Calculator", "window"), ("17", "text")] };
        let other_app = FakeWindow { hwnd: 2, elements: vec![("7", "button"), ("Approve", "button")] };
        // `other_app` is never offered to the lookup: only the focused window is in scope.
        assert_eq!(unscoped_scope(Some(&front)).len(), 1);
        assert_eq!(fast_pick(Some(&front), "Approve"), None);
        // "7" is a substring of the focused window's "17": that may match, the
        // other app's exact "7" must not.
        assert_eq!(fast_pick(Some(&front), "7"), Some((1, "17", "text")));
        assert!(fast_pick(Some(&other_app), "7").is_some(), "control: the fake search does find it when in scope");
        // No focused window: nothing is searched at all.
        assert!(unscoped_scope::<&FakeWindow>(None).is_empty());
        assert_eq!(fast_pick(None, "Approve"), None);
    }

    /// The `_fast` lookups go through the focused-window scope only and never
    /// call the every-app walk, so the hazard cannot come back unnoticed.
    #[test]
    fn the_fast_lookups_never_walk_every_app() {
        let src = include_str!("tree.rs");
        for sig in ["pub fn find_by_name_fast(", "pub fn find_by_role_fast(", "pub fn describe_screen_fast("] {
            let start = src.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
            let body = &src[start..start + src[start..].find("\n    }\n").expect("end of fn")];
            assert!(body.contains("focused_windows()?"), "{sig} is not scoped to the focused window:\n{body}");
            for global in ["windows_all(", "find_by_name(", "find_by_role(", "windows_named("] {
                assert!(!body.contains(global), "{sig} walks every app via {global}:\n{body}");
            }
        }
    }

    #[test]
    fn an_exact_name_beats_a_substring_and_a_control_beats_a_label() {
        let label = |&(n, r): &(&str, &str)| (n.to_string(), r.to_string());
        let hits = vec![("Approve all", "button"), ("Approve", "text"), ("approve", "button")];
        assert_eq!(pick_by_name(hits, "Approve", label), Some(("approve", "button")));
        let hits = vec![("Approve all", "button"), ("Approve", "text")];
        assert_eq!(pick_by_name(hits, "Approve", label), Some(("Approve", "text")));
        assert_eq!(pick_by_name(Vec::<(&str, &str)>::new(), "x", label), None);
    }

    #[test]
    fn an_on_screen_window_missing_from_ax_is_not_an_empty_list() {
        let out = with_unexposed_windows(Vec::new(), &[(4242, 1)]);
        assert_eq!(out.len(), 1, "list_windows must not pretend the app has zero windows");
        assert_eq!(out[0].pid, 4242);
        assert_eq!(out[0].hwnd, 0, "there is no AX element to drive");
        assert!(!out[0].focused);
        assert_eq!(out[0].state, "normal");
        assert!(out[0].name.starts_with(UNEXPOSED_WINDOW_PREFIX));
        assert!(out[0].name.contains("1 on-screen window"));
        assert_eq!(unexposed_for_pid(&out, 4242), Some(out[0].name.as_str()));
        assert_eq!(unexposed_for_pid(&out, 1), None);
    }

    #[test]
    fn unexposed_rows_are_appended_after_windows_ax_did_return() {
        let out = with_unexposed_windows(
            vec![WindowInfo { name: "Notes".into(), pid: 7, focused: true, hwnd: 3, state: "normal" }],
            &[(8, 2), (0, 4), (9, 0)],
        );
        assert_eq!(out.len(), 2, "pid 0 and a zero count are not rows");
        assert_eq!(out[0].name, "Notes");
        assert_eq!(out[0].hwnd, 3);
        assert!(out[1].name.contains("2 on-screen windows"), "{}", out[1].name);
        assert_eq!(out[1].pid, 8);
        assert_eq!(out[1].hwnd, 0);
    }

    #[test]
    fn no_unexposed_apps_leaves_the_list_unchanged() {
        let out = with_unexposed_windows(
            vec![WindowInfo { name: "Notes".into(), pid: 7, focused: false, hwnd: 3, state: "minimized" }],
            &[],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].state, "minimized");
        assert!(unexposed_for_pid(&out, 7).is_none());
    }

    #[test]
    fn a_default_element_is_inert_not_fabricated() {
        let e = UiaElement::default();
        assert_eq!(e.name(), "");
        assert!(e.bounding_rect().is_none());
        assert!(e.value_text().is_none());
        assert!(e.is_enabled_checked().is_none());
    }
}
