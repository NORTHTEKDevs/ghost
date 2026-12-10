//! macOS backend descriptor. The native engine is `crates/ghost-macos`; its first
//! slice (AXUIElement discovery, act and verify, and display capture) is
//! verified live, see `docs/macos-report.md`.
//!
//! What follows is the original implementation map, kept as the map of what is
//! still left. `capabilities_for(Platform::MacOS)` claims only what the live
//! suite has verified on a Mac.
//!
//! # Implementation map (what each capability needs on macOS)
//! - Element discovery / roles / enabled state: **Accessibility API** —
//!   `AXUIElement` (kAXChildrenAttribute, kAXRoleAttribute, kAXEnabledAttribute,
//!   kAXValueAttribute). Requires the app to be granted Accessibility permission
//!   in System Settings > Privacy & Security.
//! - Act (click/press): `AXUIElementPerformAction(kAXPressAction)`. NOTE: verify
//!   whether this activates the target window — if it does, background dispatch
//!   needs `CGEvent` posted to the window's connection, or `AXUIElementSetAttribute`
//!   for value changes.
//! - Type: `AXUIElementSetAttributeValue(kAXValueAttribute)` (background-safe,
//!   like ValuePattern.SetValue on Windows), or synthesized `CGEvent` keystrokes.
//! - Background dispatch (no focus steal): AX value-set + press are the closest
//!   analogue; there is no exact equivalent of Windows posted window messages —
//!   this capability may be PARTIAL on macOS. Measure it before claiming it.
//! - Screenshot / window capture: **ScreenCaptureKit** (`SCScreenshotManager`) or
//!   legacy `CGWindowListCreateImage`. Needs Screen Recording permission.
//! - Key input: `CGEventCreateKeyboardEvent` + `CGEventPost`.
//! - Vision grounding: reuse `ghost-ground` (already OS-agnostic).
//!
//! Suggested crates: `accessibility` / `accessibility-sys`, `core-graphics`,
//! `core-foundation`, `objc2` + `objc2-app-kit`. Build+test target:
//! `aarch64-apple-darwin` on a Mac. See `docs/cross-platform.md`.

use crate::{capabilities_for, Backend, Capabilities, Platform};

pub struct MacBackend;

impl Backend for MacBackend {
    fn platform(&self) -> Platform {
        Platform::MacOS
    }
    fn capabilities(&self) -> Capabilities {
        capabilities_for(Platform::MacOS)
    }
}
