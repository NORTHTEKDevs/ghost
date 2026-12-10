//! Whole-display capture through CoreGraphics (`CGDisplayCreateImage`).
//!
//! Needs the Screen Recording permission for the app that launched Ghost.
//! Without it macOS returns no error: the image just lacks every other app's
//! windows (wallpaper and menu bar only). The return code cannot tell the two
//! apart, so callers that must not be fooled check [`screen_capture_trusted`].
//! `CGDisplayCreateImage` is deprecated in favour of ScreenCaptureKit; it is
//! used because it is synchronous and needs no Objective-C runtime.

use crate::error::CoreError;
use core_graphics::display::CGDisplay;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

/// Whether this process may capture other apps' windows (Screen Recording grant).
pub fn screen_capture_trusted() -> bool {
    // SAFETY: no arguments; reads TCC state, never prompts.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Main display as packed RGBA: the buffer, its width and height in pixels, and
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
        return Err(CoreError::CaptureFailed(format!(
            "short pixel buffer: {} < {}",
            bytes.len(),
            stride * h
        )));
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

/// `rect` (screen points; `None` is the whole display) as packed RGBA, with its
/// size in pixels.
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
