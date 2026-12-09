//! Whole-display capture through CoreGraphics (`CGDisplayCreateImage`).
//!
//! Needs the **Screen Recording** permission for the process that launched
//! Ghost. Without it macOS does not return an error: it hands back an image
//! with every other app's windows removed (just wallpaper and the menu bar).
//! That is indistinguishable from a real capture by return code alone, so
//! [`grab_rgba`] reports it only through [`screen_capture_trusted`], and
//! callers that must not be fooled (the report's live test) check that first.
//! `CGDisplayCreateImage` is deprecated in favour of ScreenCaptureKit; it is
//! used here because it is synchronous and needs no Objective-C runtime.

use crate::error::CoreError;
use core_graphics::display::CGDisplay;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

/// Whether this process may capture other apps' pixels (Screen Recording grant).
pub fn screen_capture_trusted() -> bool {
    // SAFETY: no arguments; reads TCC state, never prompts.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Full main-display frame as packed RGBA, plus (width, height) in pixels and
/// the pixels-per-point scale (2.0 on Retina).
pub fn grab_rgba() -> Result<(Vec<u8>, usize, usize, f64), CoreError> {
    let d = CGDisplay::main();
    let img = d
        .image()
        .ok_or_else(|| CoreError::CaptureFailed("CGDisplayCreateImage returned null".into()))?;
    let (w, h, stride) = (img.width(), img.height(), img.bytes_per_row());
    let data = img.data();
    let bytes = data.bytes();
    if bytes.len() < stride * h {
        return Err(CoreError::CaptureFailed(format!("short pixel buffer: {} < {}", bytes.len(), stride * h)));
    }
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &bytes[y * stride..y * stride + w * 4];
        for x in 0..w {
            let px = &row[x * 4..x * 4 + 4];
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]); // BGRA -> RGBA
        }
    }
    let points_w = d.bounds().size.width.max(1.0);
    Ok((rgba, w, h, w as f64 / points_w))
}

/// Capture `rect` (screen points; `None` = whole display) as packed RGBA with
/// its pixel size.
pub fn grab_region_rgba(rect: Option<(i32, i32, i32, i32)>) -> Result<(Vec<u8>, usize, usize), CoreError> {
    let (full, w, h, scale) = grab_rgba()?;
    let Some((l, t, r, b)) = rect else { return Ok((full, w, h)) };
    let px = |v: i32| ((v as f64 * scale).round().max(0.0)) as usize;
    let (l, t) = (px(l).min(w), px(t).min(h));
    let (r, b) = (px(r).clamp(l, w), px(b).clamp(t, h));
    let (cw, ch) = (r - l, b - t);
    if cw == 0 || ch == 0 {
        return Err(CoreError::CaptureFailed("capture rect is empty or off-screen".into()));
    }
    Ok((super::screen::crop_rgba(&full, w, l, t, cw, ch), cw, ch))
}
