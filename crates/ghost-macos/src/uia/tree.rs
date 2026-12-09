//! Element search and window management, over the macOS Accessibility API.
//!
//! Real `AXUIElement` queries: windows come from each GUI app's `AXWindows`,
//! elements from a bounded pre-order walk of `AXChildren`. A process that has
//! not been granted Accessibility gets the OS's own answer
//! (`kAXErrorAPIDisabled`, surfaced by [`super::ax::ax_error`] with the exact
//! permission to grant) -- never an empty result that would read as "searched,
//! found nothing". `UiaTree::new()` does no AX call at all (it does none on
//! Windows either), so `GhostSession::new()` still succeeds without the grant
//! and `ghost_shell` / the CDP browser tools keep working.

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

fn ax_err(e: ax::AXError, ctx: &str) -> CoreError {
    ax::ax_error(e, ctx)
}

fn title_of(w: &Ax) -> String {
    w.string_attr("AXTitle").unwrap_or_default()
}

/// Every window of every GUI app, front-to-back, with its interned handle.
fn windows_all() -> Result<Vec<(Ax, isize)>, CoreError> {
    let ws = ax::all_windows().map_err(|e| ax_err(e, "list windows (AXWindows)"))?;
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

/// Walk `windows`, collecting up to `cap` elements for which `pred` holds.
fn collect(windows: &[(Ax, isize)], cap: usize, mut pred: impl FnMut(&UiaElement) -> bool) -> Vec<UiaElement> {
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

/// Best of several name matches: an exact (case-insensitive) match beats a
/// substring match, and among equals an interactive control beats a label --
/// a form's "Invoice" caption must not shadow its "Invoice" field.
fn pick_by_name(hits: Vec<UiaElement>, name: &str) -> Option<UiaElement> {
    let want = name.to_lowercase();
    hits.into_iter()
        .map(|e| {
            let n = e.name().to_lowercase();
            let rank = (n != want, !INTERACTIVE_ROLES.contains(&e.role_name()));
            (rank, e)
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, e)| e)
}

fn find_name(windows: &[(Ax, isize)], name: &str) -> Option<UiaElement> {
    let want = name.to_lowercase();
    pick_by_name(collect(windows, 64, |e| e.name().to_lowercase().contains(&want)), name)
}

fn find_role(windows: &[(Ax, isize)], role: &str) -> Option<UiaElement> {
    collect(windows, 1, |e| role_matches(role, e)).into_iter().next()
}

/// The frontmost app's focused window (empty if there is none).
fn focused_windows() -> Result<Vec<(Ax, isize)>, ax::AXError> {
    Ok(ax::focused_window()?
        .map(|w| {
            let h = ax::intern_window(&w);
            vec![(w, h)]
        })
        .unwrap_or_default())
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

    pub fn find_by_name(&self, name: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_name(&windows_all()?, name))
    }

    pub fn find_by_role(&self, role: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_role(&windows_all()?, role))
    }

    pub fn find_by_name_in_hwnd(&self, hwnd: isize, name: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_name(&window_for(hwnd)?, name))
    }

    pub fn find_by_role_in_hwnd(&self, hwnd: isize, role: &str) -> Result<Option<UiaElement>, CoreError> {
        Ok(find_role(&window_for(hwnd)?, role))
    }

    /// Foreground window first, then every window (an AX error on the
    /// foreground lookup just means the full walk). Same contract as
    /// `ghost-core`'s `find_by_name_fast`. The fallback matters on macOS: a
    /// full walk costs about 2.4 ms per node of *every* app's windows, so a
    /// large Finder window made each first lookup take over 3 s.
    pub fn find_by_name_fast(&self, name: &str) -> Result<Option<UiaElement>, CoreError> {
        if let Some(hit) = find_name(&focused_windows().unwrap_or_default(), name) {
            return Ok(Some(hit));
        }
        self.find_by_name(name)
    }

    pub fn find_by_role_fast(&self, role: &str) -> Result<Option<UiaElement>, CoreError> {
        if let Some(hit) = find_role(&focused_windows().unwrap_or_default(), role) {
            return Ok(Some(hit));
        }
        self.find_by_role(role)
    }

    /// The frontmost app's focused window only: what the human is looking at.
    pub fn describe_screen_fast(&self) -> Result<Vec<ElementDescriptor>, CoreError> {
        let ws = focused_windows().map_err(|e| ax_err(e, "AXFocusedWindow"))?;
        Ok(describe(&ws))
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
            want.as_ref().is_none_or(|n| e.name().to_lowercase().contains(n)) && role.is_none_or(|r| role_matches(r, e))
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
        let sys = Ax::system_wide().ok_or_else(|| CoreError::Desktop("AXUIElementCreateSystemWide returned null".into()))?;
        let hit = sys.element_at(x as f32, y as f32).map_err(|e| ax_err(e, "AXUIElementCopyElementAtPosition"))?;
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

pub fn list_windows() -> Result<Vec<WindowInfo>, CoreError> {
    let focused = ax::focused_window().ok().flatten();
    Ok(ax::all_windows()
        .map_err(|e| ax_err(e, "list windows (AXWindows)"))?
        .iter()
        .filter(|w| !title_of(w).is_empty())
        .map(|w| window_info(w, focused.as_ref()))
        .collect())
}

fn find_window(name: &str) -> Result<Ax, CoreError> {
    let want = name.to_lowercase();
    ax::all_windows()
        .map_err(|e| ax_err(e, "list windows (AXWindows)"))?
        .into_iter()
        .find(|w| title_of(w).to_lowercase().contains(&want))
        .ok_or(CoreError::WindowGone)
}

fn raise(w: &Ax) -> Result<(), CoreError> {
    if let Some(app) = w.pid().and_then(|p| Ax::app(p as i32)) {
        app.set_bool("AXFrontmost", true).map_err(|e| ax_err(e, "set AXFrontmost"))?;
    }
    let _ = w.set_bool("AXMain", true);
    w.perform("AXRaise").map_err(|e| ax_err(e, "AXRaise"))
}

pub fn focus_window(name: &str) -> Result<(), CoreError> {
    raise(&find_window(name)?)
}

fn press_button(w: &Ax, attr: &str) -> Result<(), CoreError> {
    let b = w
        .element_attr(attr)
        .ok_or(CoreError::Unsupported { op: "window button", needs: "a window with an AX zoom/close button" })?;
    b.perform("AXPress").map_err(|e| ax_err(e, "AXPress (window button)"))
}

fn apply_state(w: &Ax, state: WindowState) -> Result<(), CoreError> {
    match state {
        WindowState::Minimize => w.set_bool("AXMinimized", true).map_err(|e| ax_err(e, "set AXMinimized")),
        WindowState::Restore => w.set_bool("AXMinimized", false).map_err(|e| ax_err(e, "clear AXMinimized")),
        WindowState::Maximize => press_button(w, "AXZoomButton"),
        WindowState::Close => press_button(w, "AXCloseButton"),
    }
}

pub fn set_window_state(name: &str, state: WindowState) -> Result<(), CoreError> {
    apply_state(&find_window(name)?, state)
}

/// macOS has no hidden-desktop / vanished-window concept for this to report.
/// Mirrors the Linux engine, which also returns an empty list.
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
    let sys = Ax::system_wide().ok_or_else(|| CoreError::Desktop("AXUIElementCreateSystemWide returned null".into()))?;
    let hit = sys.element_at(x as f32, y as f32).map_err(|e| ax_err(e, "AXUIElementCopyElementAtPosition"))?;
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

    #[test]
    fn a_default_element_is_inert_not_fabricated() {
        let e = UiaElement::default();
        assert_eq!(e.name(), "");
        assert!(e.bounding_rect().is_none());
        assert!(e.value_text().is_none());
        assert!(e.is_enabled_checked().is_none());
    }
}
