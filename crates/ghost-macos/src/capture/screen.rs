//! Whole-frame/region capture and encoding.
//!
//! Whole-display and region capture are real (CoreGraphics, see `display.rs`;
//! Screen Recording permission required). Per-window capture and marked
//! captures need ScreenCaptureKit and still honestly refuse. `crop_rgba` is pure buffer slicing
//! over an already-captured frame (no OS call), so it is ported verbatim;
//! it is what `ghost-session/src/session.rs` calls directly
//! (`crate::engine::capture::screen::crop_rgba`) to re-crop a cached frame on
//! a capture timeout -- unreachable here since captures never succeed, but
//! correct and tested on its own merits regardless.

use crate::error::CoreError;

/// Image output format for `capture_screen_region`. Pure data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFormat {
    Png,
    Jpeg(u8),
}

pub fn capture_screen() -> Result<Vec<u8>, CoreError> {
    capture_screen_region(None, None, CaptureFormat::Png)
}

/// Capture `rect` (screen points, `None` = main display), optionally downscale
/// so the long edge is at most `max_dim`, and encode. Needs the Screen
/// Recording permission to show anything but the wallpaper (see `display.rs`).
pub fn capture_screen_region(
    rect: Option<(i32, i32, i32, i32)>,
    max_dim: Option<u32>,
    format: CaptureFormat,
) -> Result<Vec<u8>, CoreError> {
    use image::{codecs::jpeg::JpegEncoder, codecs::png::PngEncoder, imageops, ImageEncoder, RgbaImage};
    let (rgba, w, h) = super::display::grab_region_rgba(rect)?;
    let mut img = RgbaImage::from_raw(w as u32, h as u32, rgba)
        .ok_or_else(|| CoreError::CaptureFailed("pixel buffer does not match its dimensions".into()))?;
    if let Some(m) = max_dim {
        let long = img.width().max(img.height());
        if m > 0 && long > m {
            let s = m as f64 / long as f64;
            img = imageops::resize(
                &img,
                ((img.width() as f64 * s).round() as u32).max(1),
                ((img.height() as f64 * s).round() as u32).max(1),
                imageops::FilterType::Triangle,
            );
        }
    }
    let mut out = Vec::new();
    let enc_err = |e: image::ImageError| CoreError::CaptureFailed(format!("encode: {e}"));
    match format {
        CaptureFormat::Png => PngEncoder::new(&mut out)
            .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
            .map_err(enc_err)?,
        CaptureFormat::Jpeg(q) => {
            let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
            JpegEncoder::new_with_quality(&mut out, q).encode_image(&rgb).map_err(enc_err)?
        }
    }
    Ok(out)
}

pub fn capture_window_printwindow(_hwnd_raw: isize) -> Result<(Vec<u8>, usize, usize), CoreError> {
    Err(CoreError::Unsupported { op: "capture_window_printwindow", needs: "ScreenCaptureKit (window capture)" })
}

pub fn capture_window_encoded(
    _hwnd: isize,
    _crop_screen: Option<(i32, i32, i32, i32)>,
    _max_dim: Option<u32>,
    _format: CaptureFormat,
) -> Result<Vec<u8>, CoreError> {
    Err(CoreError::Unsupported { op: "capture_window_encoded", needs: "ScreenCaptureKit (window capture)" })
}

pub fn capture_region_marked_jpeg(
    _rect: Option<(i32, i32, i32, i32)>,
    _marks_native: &[super::marks::Mark],
    _max_dim: u32,
    _quality: u8,
) -> Result<Vec<u8>, CoreError> {
    // ghost-core's version captures first, then draws marks, then encodes.
    // The capture step is the one that needs an OS call (ScreenCaptureKit),
    // so this fails at exactly that point -- the mark-drawing/JPEG-encoding
    // steps are unreachable either way and are not implemented here.
    Err(CoreError::Unsupported { op: "capture_region_marked_jpeg", needs: "ScreenCaptureKit" })
}

/// Crop an already-packed RGBA frame (`full_w` wide) to a sub-rect. Pure
/// buffer slicing -- ported verbatim from `ghost_core::capture::screen::crop_rgba`.
pub fn crop_rgba(full: &[u8], full_w: usize, l: usize, t: usize, cw: usize, ch: usize) -> Vec<u8> {
    let mut out = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src = ((t + y) * full_w + l) * 4;
        let dst = y * cw * 4;
        if src + cw * 4 <= full.len() {
            out[dst..dst + cw * 4].copy_from_slice(&full[src..src + cw * 4]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_capture_still_refuses_honestly() {
        assert!(matches!(capture_window_printwindow(1), Err(CoreError::Unsupported { .. })));
    }

    #[test]
    fn crop_rgba_extracts_the_requested_subrect() {
        // 2x2 frame, each pixel a distinct color.
        let full: Vec<u8> = vec![
            1, 1, 1, 255, 2, 2, 2, 255, //
            3, 3, 3, 255, 4, 4, 4, 255,
        ];
        let cropped = crop_rgba(&full, 2, 1, 0, 1, 1);
        assert_eq!(cropped, vec![2, 2, 2, 255]);
    }
}
