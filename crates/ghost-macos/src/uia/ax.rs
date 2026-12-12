//! Thin wrapper over the macOS Accessibility C API (`AXUIElement`, in the
//! ApplicationServices framework).
//!
//! Every function is a direct call into the OS and keeps the raw `AXError`
//! code of a failure. The one that matters most is `kAXErrorAPIDisabled`
//! (-25211): the app that launched this process has not been granted
//! Accessibility in System Settings → Privacy & Security. [`ax_error`] reports
//! it and, outside tests and headless sessions, asks once via
//! [`crate::permissions::prompt_for_accessibility`].

use std::ffi::c_void;
use std::sync::Mutex;

use core_foundation::array::CFArray;
use core_foundation::base::{CFGetTypeID, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use crate::error::CoreError;

pub type AXError = i32;
pub const AX_OK: AXError = 0;
pub const AX_API_DISABLED: AXError = -25211;
pub const AX_NO_VALUE: AXError = -25212;
pub const AX_ATTRIBUTE_UNSUPPORTED: AXError = -25205;
pub const AX_ACTION_UNSUPPORTED: AXError = -25206;
pub const AX_INVALID_UI_ELEMENT: AXError = -25202;
pub const AX_CANNOT_COMPLETE: AXError = -25204;
pub const AX_NOT_IMPLEMENTED: AXError = -25208;

const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;
/// `kAXValueCFRangeType`. `AXSelectedTextRange` is a CFRange of UTF-16 units.
const AX_VALUE_CF_RANGE: u32 = 4;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, attr: CFStringRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, attr: CFStringRef, value: CFTypeRef) -> AXError;
    fn AXUIElementIsAttributeSettable(el: CFTypeRef, attr: CFStringRef, out: *mut bool) -> AXError;
    fn AXUIElementPerformAction(el: CFTypeRef, action: CFStringRef) -> AXError;
    fn AXUIElementGetPid(el: CFTypeRef, pid: *mut i32) -> AXError;
    fn AXUIElementCopyElementAtPosition(el: CFTypeRef, x: f32, y: f32, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementSetMessagingTimeout(el: CFTypeRef, secs: f32) -> AXError;
    fn AXValueGetValue(value: CFTypeRef, ty: u32, out: *mut c_void) -> bool;
    fn AXValueCreate(ty: u32, value: *const c_void) -> CFTypeRef;
}

/// Whether the app that launched this process is trusted for Accessibility.
/// The grant belongs to that app (a terminal, an MCP host), not to the binary.
pub fn is_trusted() -> bool {
    // SAFETY: no arguments, no pointers.
    unsafe { AXIsProcessTrusted() }
}

/// Map a raw `AXError` to the engine error. `kAXErrorAPIDisabled` names the
/// permission to grant; everything else keeps its code and name.
pub fn ax_error(code: AXError, ctx: &str) -> CoreError {
    if code == AX_API_DISABLED {
        // The dialog is once per process. Entry points also ask before the
        // call; this covers an AX failure that did not go through them.
        crate::permissions::prompt_for_accessibility();
        return CoreError::Desktop(crate::permissions::accessibility_denied(&format!(
            "AXError {code} (kAXErrorAPIDisabled) in {ctx}"
        )));
    }
    let name = match code {
        AX_NO_VALUE => "kAXErrorNoValue",
        AX_ATTRIBUTE_UNSUPPORTED => "kAXErrorAttributeUnsupported",
        AX_ACTION_UNSUPPORTED => "kAXErrorActionUnsupported",
        AX_INVALID_UI_ELEMENT => "kAXErrorInvalidUIElement",
        AX_CANNOT_COMPLETE => "kAXErrorCannotComplete",
        AX_NOT_IMPLEMENTED => "kAXErrorNotImplemented",
        _ => "AXError",
    };
    CoreError::Desktop(format!("Accessibility call failed in {ctx}: {name} ({code})"))
}

/// A retained `AXUIElementRef`.
#[derive(Clone)]
pub struct Ax {
    inner: CFType,
}

// SAFETY: an AXUIElementRef is an immutable, reference-counted CFType, and the
// AX client API may be called from any thread.
unsafe impl Send for Ax {}
unsafe impl Sync for Ax {}

impl std::fmt::Debug for Ax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ax({:?})", self.inner.as_CFTypeRef())
    }
}

impl Ax {
    fn from_create(r: CFTypeRef) -> Option<Self> {
        if r.is_null() {
            return None;
        }
        // SAFETY: `r` is an owned (+1) reference from a Create/Copy function.
        Some(Ax { inner: unsafe { CFType::wrap_under_create_rule(r) } })
    }

    pub fn app(pid: i32) -> Option<Self> {
        // SAFETY: plain value argument; returns +1 reference or null.
        let a = Self::from_create(unsafe { AXUIElementCreateApplication(pid) })?;
        // A hung app must not hang Ghost: 1.5 s per AX call.
        // SAFETY: `a` holds a valid element.
        unsafe { AXUIElementSetMessagingTimeout(a.inner.as_CFTypeRef(), 1.5) };
        Some(a)
    }

    pub fn system_wide() -> Option<Self> {
        crate::permissions::prompt_for_accessibility();
        // SAFETY: no arguments; returns +1 reference.
        Self::from_create(unsafe { AXUIElementCreateSystemWide() })
    }

    pub fn same(&self, other: &Ax) -> bool {
        self.inner == other.inner
    }

    pub fn pid(&self) -> Option<u32> {
        let mut pid = 0i32;
        // SAFETY: valid element, valid out pointer.
        let e = unsafe { AXUIElementGetPid(self.inner.as_CFTypeRef(), &mut pid) };
        (e == AX_OK && pid > 0).then_some(pid as u32)
    }

    /// Raw attribute read. `Ok(None)` = the element has no such value
    /// (`kAXErrorNoValue` / `AttributeUnsupported`); `Err` = a real failure
    /// (permission, stale element, timeout).
    pub fn attr(&self, name: &str) -> Result<Option<CFType>, AXError> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: valid element/key, valid out pointer.
        let e = unsafe {
            AXUIElementCopyAttributeValue(self.inner.as_CFTypeRef(), key.as_concrete_TypeRef(), &mut out)
        };
        match e {
            AX_OK if !out.is_null() => {
                // SAFETY: Copy function returned an owned reference.
                Ok(Some(unsafe { CFType::wrap_under_create_rule(out) }))
            }
            AX_OK | AX_NO_VALUE | AX_ATTRIBUTE_UNSUPPORTED | AX_NOT_IMPLEMENTED => Ok(None),
            other => Err(other),
        }
    }

    pub fn string_attr(&self, name: &str) -> Option<String> {
        let v = self.attr(name).ok().flatten()?;
        cf_to_string(&v)
    }

    pub fn bool_attr(&self, name: &str) -> Option<bool> {
        let v = self.attr(name).ok().flatten()?;
        if v.type_of() == CFBoolean::type_id() {
            // SAFETY: type id checked.
            let b = unsafe { CFBoolean::wrap_under_get_rule(v.as_CFTypeRef() as _) };
            return Some(b.into());
        }
        if v.type_of() == CFNumber::type_id() {
            // SAFETY: type id checked.
            let n = unsafe { CFNumber::wrap_under_get_rule(v.as_CFTypeRef() as _) };
            return n.to_i64().map(|i| i != 0);
        }
        None
    }

    /// Child elements under attribute `name` (`AXChildren`, `AXWindows`, ...).
    pub fn elements_attr(&self, name: &str) -> Result<Vec<Ax>, AXError> {
        let Some(v) = self.attr(name)? else { return Ok(Vec::new()) };
        if v.type_of() != CFArray::<CFType>::type_id() {
            return Ok(Vec::new());
        }
        // SAFETY: type id checked.
        let arr: CFArray<CFType> = unsafe { CFArray::wrap_under_get_rule(v.as_CFTypeRef() as _) };
        Ok(arr.iter().map(|i| Ax { inner: (*i).clone() }).collect())
    }

    pub fn element_attr(&self, name: &str) -> Option<Ax> {
        self.attr(name).ok().flatten().map(|inner| Ax { inner })
    }

    fn pair_attr(&self, name: &str, ty: u32) -> Option<(f64, f64)> {
        let v = self.attr(name).ok().flatten()?;
        let mut buf = [0f64; 2]; // CGPoint / CGSize: two f64
        // SAFETY: `buf` is 16 writable bytes, exactly a CGPoint/CGSize.
        let ok = unsafe { AXValueGetValue(v.as_CFTypeRef(), ty, buf.as_mut_ptr().cast()) };
        ok.then_some((buf[0], buf[1]))
    }

    /// `(left, top, right, bottom)` in screen points, from AXPosition + AXSize.
    pub fn frame(&self) -> Option<(i32, i32, i32, i32)> {
        let (x, y) = self.pair_attr("AXPosition", AX_VALUE_CGPOINT)?;
        let (w, h) = self.pair_attr("AXSize", AX_VALUE_CGSIZE)?;
        Some((x as i32, y as i32, (x + w) as i32, (y + h) as i32))
    }

    pub fn is_settable(&self, name: &str) -> bool {
        let key = CFString::new(name);
        let mut s = false;
        // SAFETY: valid element/key/out pointer.
        let e = unsafe {
            AXUIElementIsAttributeSettable(self.inner.as_CFTypeRef(), key.as_concrete_TypeRef(), &mut s)
        };
        e == AX_OK && s
    }

    fn set_raw(&self, name: &str, value: CFTypeRef) -> Result<(), AXError> {
        let key = CFString::new(name);
        // SAFETY: valid element/key/value.
        let e = unsafe {
            AXUIElementSetAttributeValue(self.inner.as_CFTypeRef(), key.as_concrete_TypeRef(), value)
        };
        if e == AX_OK {
            Ok(())
        } else {
            Err(e)
        }
    }

    pub fn set_string(&self, name: &str, s: &str) -> Result<(), AXError> {
        let v = CFString::new(s);
        self.set_raw(name, v.as_CFTypeRef())
    }

    /// Set a CFRange attribute (`AXSelectedTextRange`). `location` and `length`
    /// are UTF-16 units, which is what AX ranges count. A range that does not
    /// fit in `CFIndex` is refused rather than truncated.
    pub fn set_cf_range(&self, name: &str, location: i64, length: i64) -> Result<(), AXError> {
        let location = isize::try_from(location).map_err(|_| AX_NOT_IMPLEMENTED)?;
        let length = isize::try_from(length).map_err(|_| AX_NOT_IMPLEMENTED)?;
        #[repr(C)]
        struct CFRange {
            location: isize,
            length: isize,
        }
        let range = CFRange { location, length };
        // SAFETY: `range` is a valid CFRange (two CFIndex). AXValueCreate copies
        // it and returns an owned (+1) AXValue, or null.
        let created = unsafe { AXValueCreate(AX_VALUE_CF_RANGE, std::ptr::from_ref(&range).cast()) };
        if created.is_null() {
            return Err(AX_NOT_IMPLEMENTED);
        }
        // SAFETY: `created` is an owned +1 reference.
        let owned = unsafe { CFType::wrap_under_create_rule(created) };
        self.set_raw(name, owned.as_CFTypeRef())
    }

    /// True for an `AXTextArea` under an `AXWebArea`: a `<textarea>` or a
    /// contenteditable element, which Chrome gives the same role, subrole and
    /// attributes. An `AXValue` write reaches the DOM of both, but only the
    /// `<textarea>` tells the page's JavaScript with an `input` event.
    pub fn is_web_text_area(&self) -> bool {
        if self.string_attr("AXRole").as_deref() != Some("AXTextArea") {
            return false;
        }
        let mut up = self.element_attr("AXParent");
        // A page's element tree is far shallower than this; the bound stops a cycle.
        for _ in 0..64 {
            let Some(parent) = up else { return false };
            if parent.string_attr("AXRole").as_deref() == Some("AXWebArea") {
                return true;
            }
            up = parent.element_attr("AXParent");
        }
        false
    }

    pub fn set_bool(&self, name: &str, b: bool) -> Result<(), AXError> {
        let v = CFBoolean::from(b);
        self.set_raw(name, v.as_CFTypeRef())
    }

    pub fn perform(&self, action: &str) -> Result<(), AXError> {
        let a = CFString::new(action);
        // SAFETY: valid element/action.
        let e = unsafe { AXUIElementPerformAction(self.inner.as_CFTypeRef(), a.as_concrete_TypeRef()) };
        if e == AX_OK {
            Ok(())
        } else {
            Err(e)
        }
    }

    pub fn element_at(&self, x: f32, y: f32) -> Result<Option<Ax>, AXError> {
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: valid element, valid out pointer.
        let e = unsafe { AXUIElementCopyElementAtPosition(self.inner.as_CFTypeRef(), x, y, &mut out) };
        if e == AX_OK {
            Ok(Self::from_create(out))
        } else {
            Err(e)
        }
    }
}

/// CFString -> String; CFNumber/CFBoolean -> their text (AXValue of a
/// checkbox or slider); anything else is `None`.
pub fn cf_to_string(v: &CFType) -> Option<String> {
    // SAFETY: CFGetTypeID on a valid CFTypeRef.
    let id = unsafe { CFGetTypeID(v.as_CFTypeRef()) };
    if id == CFString::type_id() {
        // SAFETY: type id checked.
        let s = unsafe { CFString::wrap_under_get_rule(v.as_CFTypeRef() as _) };
        return Some(s.to_string());
    }
    if id == CFNumber::type_id() {
        // SAFETY: type id checked.
        let n = unsafe { CFNumber::wrap_under_get_rule(v.as_CFTypeRef() as _) };
        return n.to_i64().map(|i| i.to_string()).or_else(|| n.to_f64().map(|f| f.to_string()));
    }
    if id == CFBoolean::type_id() {
        // SAFETY: type id checked.
        let b = unsafe { CFBoolean::wrap_under_get_rule(v.as_CFTypeRef() as _) };
        return Some(bool::from(b).to_string());
    }
    None
}

// Window handles: interned AX window elements, as ghost-linux interns AT-SPI
// (bus, path) pairs. `0` means none.

static WINDOWS: Mutex<Vec<Ax>> = Mutex::new(Vec::new());

/// Handle for `w`, stable for the life of the process. Entries are never
/// evicted: a closed window's handle resolves to a dead element whose actions
/// fail with `kAXErrorInvalidUIElement`.
pub fn intern_window(w: &Ax) -> isize {
    let mut t = WINDOWS.lock().unwrap();
    if let Some(i) = t.iter().position(|e| e.same(w)) {
        return i as isize + 1;
    }
    t.push(w.clone());
    t.len() as isize
}

pub fn resolve_window(h: isize) -> Option<Ax> {
    if h <= 0 {
        return None;
    }
    WINDOWS.lock().unwrap().get(h as usize - 1).cloned()
}

// App discovery: CGWindowList gives pid and layer without any permission; titles
// and everything else come from AX and need the Accessibility grant.

/// `d[key]` as an integer, `None` if absent or not a CFNumber.
fn dict_i64(d: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<i64> {
    let v = d.find(key)?;
    if v.type_of() != CFNumber::type_id() {
        return None;
    }
    // SAFETY: type id checked.
    unsafe { CFNumber::wrap_under_get_rule(v.as_CFTypeRef() as _) }.to_i64()
}

/// Pids that own at least one normal (layer 0) window, front-to-back.
pub fn gui_pids() -> Vec<i32> {
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll,
    };
    let options = kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements;
    let Some(list) = copy_window_info(options, kCGNullWindowID) else {
        return Vec::new();
    };
    let layer_key = CFString::new("kCGWindowLayer");
    let pid_key = CFString::new("kCGWindowOwnerPID");
    let mut pids = Vec::new();
    for item in list.iter() {
        // SAFETY: each element of the window-info array is a CFDictionary.
        let d: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(*item as _) };
        if let (Some(0), Some(p)) = (dict_i64(&d, &layer_key), dict_i64(&d, &pid_key)) {
            let p = p as i32;
            if !pids.contains(&p) {
                pids.push(p);
            }
        }
    }
    pids
}

/// Every AX window of every GUI app. An untrusted process gets
/// `Err(kAXErrorAPIDisabled)` from the first app.
pub fn all_windows() -> Result<Vec<Ax>, AXError> {
    crate::permissions::prompt_for_accessibility();
    let mut out = Vec::new();
    let mut first_err = None;
    for pid in gui_pids() {
        let Some(app) = Ax::app(pid) else { continue };
        match app.elements_attr("AXWindows") {
            Ok(ws) => out.extend(ws),
            Err(e) => {
                if e == AX_API_DISABLED {
                    return Err(e);
                }
                first_err.get_or_insert(e);
            }
        }
    }
    if out.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    Ok(out)
}

/// The frontmost app's focused window, if any.
pub fn focused_window() -> Result<Option<Ax>, AXError> {
    let Some(sys) = Ax::system_wide() else { return Ok(None) };
    let Some(app) = sys.attr("AXFocusedApplication")?.map(|inner| Ax { inner }) else { return Ok(None) };
    Ok(app.element_attr("AXFocusedWindow"))
}

/// The frontmost app's focused UI element (`AXFocusedUIElement`), if any.
///
/// Messaging is bounded to 1.5 s, the same cap as [`Ax::app`]: the default of
/// 0 waits forever, and a hung target must not stall a clear.
pub fn focused_ui_element() -> Result<Option<Ax>, AXError> {
    let Some(sys) = Ax::system_wide() else { return Ok(None) };
    // SAFETY: each receiver holds a valid element. The timeout is a plain f32.
    unsafe { AXUIElementSetMessagingTimeout(sys.inner.as_CFTypeRef(), 1.5) };
    let Some(app) = sys.attr("AXFocusedApplication")?.map(|inner| Ax { inner }) else { return Ok(None) };
    // SAFETY: `app` holds a valid element.
    unsafe { AXUIElementSetMessagingTimeout(app.inner.as_CFTypeRef(), 1.5) };
    let Some(el) = app.element_attr("AXFocusedUIElement") else { return Ok(None) };
    // SAFETY: `el` holds a valid element.
    unsafe { AXUIElementSetMessagingTimeout(el.inner.as_CFTypeRef(), 1.5) };
    Ok(Some(el))
}

/// Pre-order walk of `root`'s subtree through `AXChildren`; `visit` returns
/// `false` to stop. Bounded by depth and `max_nodes`, so a huge tree (a web
/// area, a big table) cannot hang a call.
pub fn walk(root: &Ax, max_nodes: usize, mut visit: impl FnMut(&Ax, usize) -> bool) {
    const MAX_DEPTH: usize = 40;
    let mut stack: Vec<(Ax, usize)> = vec![(root.clone(), 0)];
    let mut seen = 0usize;
    while let Some((el, depth)) = stack.pop() {
        seen += 1;
        if seen > max_nodes || !visit(&el, depth) {
            return;
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        if let Ok(kids) = el.elements_attr("AXChildren") {
            for k in kids.into_iter().rev() {
                stack.push((k, depth + 1));
            }
        }
    }
}
