//! Whole-display capture through CoreGraphics (`CGDisplayCreateImage`).
//!
//! Needs the Screen Recording permission for the app that launched Ghost.
//! Without it macOS returns no error: the image just lacks every other app's
//! windows (wallpaper and menu bar only). The return code cannot tell the two
//! apart, so every capture checks [`screen_capture_trusted`]
//! (`CGPreflightScreenCaptureAccess`) first and fails with `CaptureFailed`
//! rather than hand back wallpaper as a screenshot. The first capture in a
//! process also asks with `CGRequestScreenCaptureAccess` when the preflight
//! is false (see [`crate::permissions::prompt_for_screen_recording`]).
//! `CGDisplayCreateImage` is deprecated in favour of ScreenCaptureKit; it is
//! used because it is synchronous and needs no Objective-C runtime.

use std::ffi::c_void;

use crate::error::CoreError;
use core_graphics::display::CGDisplay;
use foreign_types::ForeignType;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGImageGetBitmapInfo(image: *const c_void) -> u32;
}

/// Whether this process may capture other apps' windows (Screen Recording grant).
pub fn screen_capture_trusted() -> bool {
    // SAFETY: no arguments; reads TCC state, never prompts.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// `Ok` only with the Screen Recording grant: without it the capture would be
/// wallpaper dressed up as a screenshot.
fn require_screen_recording(trusted: bool) -> Result<(), CoreError> {
    if trusted {
        return Ok(());
    }
    Err(CoreError::CaptureFailed(crate::permissions::screen_recording_denied()))
}

// CGBitmapInfo fields (CGImage.h).
const ALPHA_INFO_MASK: u32 = 0x1F;
const FLOAT_COMPONENTS: u32 = 1 << 8;
const BYTE_ORDER_MASK: u32 = 0x7000;
const BYTE_ORDER_32_LITTLE: u32 = 2 << 12;
const BYTE_ORDER_32_BIG: u32 = 4 << 12;
const PIXEL_FORMAT_MASK: u32 = 0xF_0000;

/// Byte offsets of red, green and blue inside one 4-byte pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Channels {
    r: usize,
    g: usize,
    b: usize,
}

/// Where the color bytes sit in a pixel of this format, or a clear error for
/// any format this reader does not decode. Supported: 8 bits per component,
/// 32 bits per pixel, one alpha or padding byte first or last, in either
/// 32-bit byte order. What `CGDisplayCreateImage` returns for an SDR display
/// is BGRA (32-bit little-endian, alpha/skip first). Anything else (64 bpp
/// HDR, float components, 10-bit packed formats) is refused rather than
/// decoded into garbage.
fn pixel_layout(bits_per_pixel: usize, bits_per_component: usize, bitmap_info: u32) -> Result<Channels, CoreError> {
    let unsupported = || {
        CoreError::CaptureFailed(format!(
            "unsupported display pixel format: {bits_per_pixel} bits per pixel, {bits_per_component} per \
             component, CGBitmapInfo {bitmap_info:#x}; only 8-bit, 32 bpp RGB (e.g. BGRA) is supported"
        ))
    };
    if bits_per_pixel != 32
        || bits_per_component != 8
        || bitmap_info & FLOAT_COMPONENTS != 0
        || bitmap_info & PIXEL_FORMAT_MASK != 0
    {
        return Err(unsupported());
    }
    // In memory order for big-endian (or default) 32-bit words.
    let alpha_first = match bitmap_info & ALPHA_INFO_MASK {
        2 | 4 | 6 => true,  // premultiplied first, first, skip first: A R G B
        1 | 3 | 5 => false, // premultiplied last, last, skip last: R G B A
        _ => return Err(unsupported()),
    };
    let big = if alpha_first { Channels { r: 1, g: 2, b: 3 } } else { Channels { r: 0, g: 1, b: 2 } };
    match bitmap_info & BYTE_ORDER_MASK {
        0 | BYTE_ORDER_32_BIG => Ok(big),
        // A little-endian 32-bit word stores its bytes reversed.
        BYTE_ORDER_32_LITTLE => Ok(Channels { r: 3 - big.r, g: 3 - big.g, b: 3 - big.b }),
        _ => Err(unsupported()),
    }
}

/// Repack `h` rows of `w` 4-byte pixels (`stride` bytes apart) as opaque RGBA.
fn to_rgba(bytes: &[u8], w: usize, h: usize, stride: usize, c: Channels) -> Result<Vec<u8>, CoreError> {
    if stride < w * 4 || bytes.len() < stride * h.saturating_sub(1) + w * 4 * usize::from(h > 0) {
        return Err(CoreError::CaptureFailed(format!(
            "short pixel buffer: {} bytes for {w}x{h} pixels at {stride} bytes per row",
            bytes.len()
        )));
    }
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &bytes[y * stride..y * stride + w * 4];
        for x in 0..w {
            let px = &row[x * 4..x * 4 + 4];
            rgba.extend_from_slice(&[px[c.r], px[c.g], px[c.b], 255]);
        }
    }
    Ok(rgba)
}

/// Main display as packed RGBA: the buffer, its width and height in pixels, and
/// the pixels-per-point scale (2.0 on Retina).
pub fn grab_rgba() -> Result<(Vec<u8>, usize, usize, f64), CoreError> {
    crate::permissions::prompt_for_screen_recording();
    require_screen_recording(screen_capture_trusted())?;
    let d = CGDisplay::main();
    let img = d
        .image()
        .ok_or_else(|| CoreError::CaptureFailed("CGDisplayCreateImage returned null".into()))?;
    // SAFETY: `img` is a live CGImageRef for the duration of the call.
    let info = unsafe { CGImageGetBitmapInfo(img.as_ptr() as *const c_void) };
    let channels = pixel_layout(img.bits_per_pixel(), img.bits_per_component(), info)?;
    let (w, h, stride) = (img.width(), img.height(), img.bytes_per_row());
    let data = img.data();
    let rgba = to_rgba(data.bytes(), w, h, stride, channels)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What CGDisplayCreateImage returns for an SDR display:
    /// kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst.
    const BGRA: u32 = BYTE_ORDER_32_LITTLE | 6;

    #[test]
    fn without_screen_recording_a_capture_fails_closed() {
        let e = require_screen_recording(false).expect_err("wallpaper must not pass as a screenshot");
        let CoreError::CaptureFailed(m) = &e else { panic!("{e}") };
        assert!(m.contains("Screen Recording"), "{m}");
        assert!(m.contains("System Settings → Privacy & Security → Screen & System Audio Recording"), "{m}");
        assert!(m.contains("restart"), "{m}");
        assert!(m.contains("Ghost binary"), "{m}");
        assert!(require_screen_recording(true).is_ok());
    }

    /// On this machine, whatever its grants: no grant means `grab_rgba` fails
    /// with that error before any CoreGraphics call.
    #[test]
    fn grab_rgba_checks_the_grant_first() {
        if !screen_capture_trusted() {
            assert!(matches!(grab_rgba(), Err(CoreError::CaptureFailed(m)) if m.contains("Screen Recording")));
        }
    }

    #[test]
    fn bgra_is_decoded_to_rgba() {
        let c = pixel_layout(32, 8, BGRA).unwrap();
        assert_eq!(c, Channels { r: 2, g: 1, b: 0 });
        // Two pixels, stride padded to 12 bytes, two rows.
        let bytes = [
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, //
            1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99,
        ];
        let rgba = to_rgba(&bytes, 2, 2, 12, c).unwrap();
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 255, 3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn other_32_bit_orders_map_their_channels() {
        // ARGB in big-endian (or default) order.
        assert_eq!(pixel_layout(32, 8, BYTE_ORDER_32_BIG | 2).unwrap(), Channels { r: 1, g: 2, b: 3 });
        assert_eq!(pixel_layout(32, 8, 4).unwrap(), Channels { r: 1, g: 2, b: 3 });
        // RGBA / RGBX.
        assert_eq!(pixel_layout(32, 8, 5).unwrap(), Channels { r: 0, g: 1, b: 2 });
        // ABGR: a little-endian RGBA word.
        assert_eq!(pixel_layout(32, 8, BYTE_ORDER_32_LITTLE | 1).unwrap(), Channels { r: 3, g: 2, b: 1 });
    }

    #[test]
    fn hdr_float_packed_and_alpha_less_formats_are_refused() {
        let refused = |bpp, bpc, info| match pixel_layout(bpp, bpc, info) {
            Err(CoreError::CaptureFailed(m)) => m.contains("unsupported display pixel format"),
            _ => false,
        };
        assert!(refused(64, 16, BGRA), "64 bpp (HDR)");
        assert!(refused(128, 32, FLOAT_COMPONENTS | 3), "float components");
        assert!(refused(32, 8, BGRA | FLOAT_COMPONENTS), "float flag");
        assert!(refused(32, 10, 0x1_0000), "10-bit packed");
        assert!(refused(32, 8, BYTE_ORDER_32_LITTLE), "alpha info None at 32 bpp");
        assert!(refused(32, 8, 7), "alpha only");
        assert!(refused(32, 8, (1 << 12) | 6), "16-bit byte order");
        assert!(refused(24, 8, 0), "24 bpp");
    }

    #[test]
    fn a_short_buffer_is_an_error_not_a_panic() {
        let c = pixel_layout(32, 8, BGRA).unwrap();
        assert!(to_rgba(&[0; 15], 2, 2, 8, c).is_err());
        assert!(to_rgba(&[0; 16], 2, 2, 4, c).is_err(), "stride shorter than a row");
        assert_eq!(to_rgba(&[0; 16], 2, 2, 8, c).unwrap().len(), 16);
        assert!(to_rgba(&[], 0, 0, 0, c).unwrap().is_empty());
    }
}
