//! Foreground window / cursor / window-rect queries, from the Accessibility API
//! and CoreGraphics. Where the answer cannot be known (no Accessibility grant,
//! no such window) the codebase's own "none" sentinels are returned: `0` for a
//! window handle, `None` for a position or rect -- the callers already treat
//! those as "cannot report this" (e.g. `hwnd == 0 -> WindowGone`).

use crate::uia::ax;

/// The focused window's handle, or `0` when none is known (including: this
/// process has no Accessibility grant).
pub fn foreground_window() -> isize {
    ax::focused_window().ok().flatten().map(|w| ax::intern_window(&w)).unwrap_or(0)
}

/// The real pointer position in screen points, from a CGEvent query (needs no
/// permission).
pub fn cursor_pos() -> Option<(i32, i32)> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    let src = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let p = CGEvent::new(src).ok()?.location();
    Some((p.x as i32, p.y as i32))
}

/// Process id owning a window; `0` when the handle is unknown.
pub fn window_pid(hwnd: isize) -> u32 {
    ax::resolve_window(hwnd).and_then(|w| w.pid()).unwrap_or(0)
}

/// `(left, top, right, bottom)` of a window in screen points; `None` for `0`
/// or a handle that no longer resolves.
pub fn window_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
    ax::resolve_window(hwnd)?.frame()
}

pub fn foreground_window_rect() -> Option<(i32, i32, i32, i32)> {
    window_rect(foreground_window())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_zero_is_the_none_sentinel() {
        assert_eq!(window_rect(0), None);
        assert_eq!(window_pid(0), 0);
    }

    #[test]
    fn cursor_pos_reports_a_real_position() {
        // CGEvent location needs no permission, so this must be Some on a Mac.
        assert!(cursor_pos().is_some());
    }
}
