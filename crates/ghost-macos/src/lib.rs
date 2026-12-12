//! Ghost's macOS engine surface.
//!
//! `ghost-session` is platform-neutral orchestration written once against
//! *an engine* (see `crates/ghost-session/src/engine.rs`): `uia`, `input`,
//! `capture`, `system`, `process`, `ocr`, `error`, with identical type and
//! function signatures on every platform. Windows gets `ghost_core`, Linux
//! gets `ghost_linux`. This crate is the third arm: the same module tree,
//! so `ghost-session`, `ghost-cli`, `ghost-mcp` and `ghost-http` compile on
//! macOS instead of failing on an empty `engine` module.
//!
//! **What is real now (first slice, verified live -- see `docs/macos-report.md`)**:
//! element discovery through the Accessibility API (`uia::ax`: `AXUIElement`
//! windows, children, role/title/value/frame), `AXPress` and `AXValue` writes
//! (`uia::patterns`), window listing/focus/state, foreground/cursor/rect
//! queries, and whole-display capture through CoreGraphics. The session layer's
//! own act-then-verify (re-read the control, diff the screen) runs on top of
//! them unchanged.
//!
//! **Implemented, unit-tested, not yet verified live** (so not claimed as
//! capabilities): CGEvent keyboard and mouse input (`input::keyboard`,
//! `input::mouse`; Accessibility-gated, an error without the grant) and
//! clipboard text through `pbcopy`/`pbpaste` (`system::clipboard`). See the
//! UNVERIFIED list in `docs/macos-report.md`.
//!
//! **What is still not implemented** and returns
//! `Err(CoreError::Unsupported { .. })` -- never `Ok(())`, never a default
//! struct dressed up as a result: per-window capture (ScreenCaptureKit),
//! marked captures, OCR (Vision.framework), background (no-focus) input
//! (`BackgroundClicker`), and `AXObserver` events (so `EventBus` never fires
//! and callers fall back to polling, as on Linux). There is no physical stop
//! hotkey. See `docs/macos-build.md` and `crates/ghost-platform/src/macos.rs`
//! for the map.
//!
//! **Permissions** (macOS attaches them to the app that launched the process,
//! not to the `ghost` binary): Accessibility for everything under `uia` and
//! for CGEvent input; Screen Recording for `capture`. The first use of a
//! missing grant, and `ghost doctor`, ask once per process
//! (`AXIsProcessTrustedWithOptions` with `kAXTrustedCheckOptionPrompt`, and
//! `CGRequestScreenCaptureAccess` after `CGPreflightScreenCaptureAccess`).
//! Tests, CI, SSH and headless sessions do not ask. Without Screen Recording
//! macOS would return wallpaper only, so every capture checks the grant and
//! fails with `CaptureFailed`. Ghost never tries to bypass either.
//!
//! The practical upshot for `GhostSession::new()`: setup needs no permission,
//! so the session constructs and CDP browser automation (`ghost-browser`) and
//! `ghost_shell` work regardless of grants.
#![cfg(target_os = "macos")]

pub mod capture;
pub mod error;
pub mod input;
pub mod ocr;
mod permission_policy;
pub mod permissions;
pub mod process;
pub mod system;
pub mod uia;
