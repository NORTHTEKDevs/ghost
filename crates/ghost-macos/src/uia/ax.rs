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

// App discovery: CGWindowList gives pid, layer and on-screen state without any
// permission; titles and everything else come from AX and need the
// Accessibility grant.
//
// A newly launched AppKit app can already own an on-screen window in
// CGWindowListCopyWindowInfo while AXWindows still returns a successful empty
// array. That used to make list_windows report nothing. We re-read AXWindows
// a few times, then try AXMainWindow and AXFocusedWindow, and if the window
// server still shows an on-screen window Accessibility did not expose, the
// caller gets a diagnostic row instead of a silent empty list.

/// One window the window server reports. Enough to cross-check AX; titles
/// stay on the accessibility element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServerWindow {
    pub pid: i32,
    pub layer: i64,
    pub on_screen: bool,
}

/// Where an app's windows came from after `AXWindows` was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSource {
    /// `AXWindows` returned at least one window.
    Listed,
    /// `AXWindows` was empty; `AXMainWindow` or `AXFocusedWindow` had one.
    Probed,
    /// The window server has on-screen layer-0 windows and Accessibility exposed none.
    Unexposed { on_screen: usize },
    /// Accessibility and the window server agree there is nothing on screen.
    Absent,
}

/// Extra `AXWindows` reads when the first came back empty while the window
/// server already shows an on-screen window. Three pauses of 40 ms, only on
/// that path.
pub(crate) const AX_WINDOWS_RETRY_LIMIT: u32 = 3;
pub(crate) const AX_WINDOWS_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

/// `AXWindows` came back empty, the window server shows `on_screen` layer-0
/// windows, and we have not used up the retries.
pub(crate) fn needs_ax_windows_retry(listed_len: usize, on_screen: usize, retries_done: u32) -> bool {
    listed_len == 0 && on_screen > 0 && retries_done < AX_WINDOWS_RETRY_LIMIT
}

/// Decide what to tell the caller. A non-empty `AXWindows` wins. Otherwise a
/// main or focused window is the list. Otherwise an on-screen window the
/// server can see is [`WindowSource::Unexposed`], not "this app has no windows".
pub(crate) fn window_source(listed_len: usize, probe_len: usize, on_screen: usize) -> WindowSource {
    if listed_len > 0 {
        WindowSource::Listed
    } else if probe_len > 0 {
        WindowSource::Probed
    } else if on_screen > 0 {
        WindowSource::Unexposed { on_screen }
    } else {
        WindowSource::Absent
    }
}

/// On-screen, normal-layer windows `pid` owns. Menu-bar layers and off-screen
/// windows do not count: those are not the window Mark saw on screen.
pub(crate) fn on_screen_normal_count(windows: &[ServerWindow], pid: i32) -> usize {
    windows.iter().filter(|w| w.pid == pid && w.layer == 0 && w.on_screen).count()
}

/// Pids that own at least one normal (layer 0) window, front-to-back.
/// Off-screen layer-0 windows still count, matching the previous `gui_pids`.
pub(crate) fn gui_pids_from(windows: &[ServerWindow]) -> Vec<i32> {
    let mut pids = Vec::new();
    for w in windows {
        if w.layer == 0 && !pids.contains(&w.pid) {
            pids.push(w.pid);
        }
    }
    pids
}

/// `AXMainWindow`, then `AXFocusedWindow` if it is a different element.
/// `same` is [`Ax::same`] in production and equality in tests.
pub(crate) fn unique_probe<T>(main: Option<T>, focused: Option<T>, same: impl Fn(&T, &T) -> bool) -> Vec<T> {
    match (main, focused) {
        (Some(m), Some(f)) if same(&m, &f) => vec![m],
        (Some(m), Some(f)) => vec![m, f],
        (Some(m), None) => vec![m],
        (None, Some(f)) => vec![f],
        (None, None) => Vec::new(),
    }
}

/// `d[key]` as an integer, `None` if absent or not a CFNumber.
fn dict_i64(d: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<i64> {
    let v = d.find(key)?;
    if v.type_of() != CFNumber::type_id() {
        return None;
    }
    // SAFETY: type id checked.
    unsafe { CFNumber::wrap_under_get_rule(v.as_CFTypeRef() as _) }.to_i64()
}

/// `d[key]` as a boolean. Missing, or any other type, is false.
fn dict_bool(d: &CFDictionary<CFString, CFType>, key: &CFString) -> bool {
    let Some(v) = d.find(key) else { return false };
    if v.type_of() == CFBoolean::type_id() {
        // SAFETY: type id checked.
        return unsafe { CFBoolean::wrap_under_get_rule(v.as_CFTypeRef() as _) }.into();
    }
    if v.type_of() == CFNumber::type_id() {
        // SAFETY: type id checked.
        return unsafe { CFNumber::wrap_under_get_rule(v.as_CFTypeRef() as _) }.to_i64() == Some(1);
    }
    false
}

fn server_windows() -> Vec<ServerWindow> {
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll,
    };
    let options = kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements;
    let Some(list) = copy_window_info(options, kCGNullWindowID) else {
        return Vec::new();
    };
    let layer_key = CFString::new("kCGWindowLayer");
    let pid_key = CFString::new("kCGWindowOwnerPID");
    let on_screen_key = CFString::new("kCGWindowIsOnscreen");
    let mut out = Vec::new();
    for item in list.iter() {
        // SAFETY: each element of the window-info array is a CFDictionary.
        let d: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(*item as _) };
        let Some(pid) = dict_i64(&d, &pid_key) else { continue };
        out.push(ServerWindow {
            pid: pid as i32,
            // A missing layer is not a normal window. gui_pids used to skip it.
            layer: dict_i64(&d, &layer_key).unwrap_or(-1),
            on_screen: dict_bool(&d, &on_screen_key),
        });
    }
    out
}

/// Pids that own at least one normal (layer 0) window, front-to-back.
pub fn gui_pids() -> Vec<i32> {
    gui_pids_from(&server_windows())
}

fn read_listed(pid: i32) -> Result<Vec<Ax>, AXError> {
    match Ax::app(pid) {
        Some(app) => app.elements_attr("AXWindows"),
        None => Ok(Vec::new()),
    }
}

fn should_reread(read: &Result<Vec<Ax>, AXError>, on_screen: usize, retries_done: u32) -> bool {
    match read {
        Ok(ws) => needs_ax_windows_retry(ws.len(), on_screen, retries_done),
        Err(_) => false,
    }
}

fn probe_windows(pid: i32) -> Vec<Ax> {
    let Some(app) = Ax::app(pid) else { return Vec::new() };
    unique_probe(app.element_attr("AXMainWindow"), app.element_attr("AXFocusedWindow"), Ax::same)
}

/// AX windows of every GUI app, plus pids whose on-screen windows AX did not
/// expose. An untrusted process gets `Err(kAXErrorAPIDisabled)`.
pub(crate) struct GatheredWindows {
    pub windows: Vec<Ax>,
    /// `(pid, on-screen layer-0 count)` for apps Accessibility answered with
    /// an empty window list while the window server showed those windows.
    pub unexposed: Vec<(i32, usize)>,
}

pub(crate) fn gather_windows() -> Result<GatheredWindows, AXError> {
    crate::permissions::prompt_for_accessibility();
    let server = server_windows();
    let mut listed = Vec::new();
    for pid in gui_pids_from(&server) {
        let read = read_listed(pid);
        if matches!(&read, Err(e) if *e == AX_API_DISABLED) {
            return Err(AX_API_DISABLED);
        }
        listed.push((pid, read));
    }
    let mut retries_done = 0u32;
    while listed.iter().any(|(pid, read)| should_reread(read, on_screen_normal_count(&server, *pid), retries_done)) {
        std::thread::sleep(AX_WINDOWS_RETRY_PAUSE);
        for (pid, read) in listed.iter_mut() {
            if !should_reread(read, on_screen_normal_count(&server, *pid), retries_done) {
                continue;
            }
            let again = read_listed(*pid);
            if matches!(&again, Err(e) if *e == AX_API_DISABLED) {
                return Err(AX_API_DISABLED);
            }
            *read = again;
        }
        retries_done += 1;
    }

    let mut windows = Vec::new();
    let mut unexposed = Vec::new();
    let mut first_err = None;
    for (pid, read) in listed {
        let on_screen = on_screen_normal_count(&server, pid);
        match read {
            Err(e) => {
                first_err.get_or_insert(e);
            }
            Ok(ws) => {
                let probe = if ws.is_empty() && on_screen > 0 { probe_windows(pid) } else { Vec::new() };
                match window_source(ws.len(), probe.len(), on_screen) {
                    WindowSource::Listed => windows.extend(ws),
                    WindowSource::Probed => windows.extend(probe),
                    WindowSource::Unexposed { on_screen } => unexposed.push((pid, on_screen)),
                    WindowSource::Absent => {}
                }
            }
        }
    }
    if windows.is_empty() && unexposed.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    Ok(GatheredWindows { windows, unexposed })
}

/// Every AX window of every GUI app, including a main or focused window
/// recovered when `AXWindows` was empty. An untrusted process gets
/// `Err(kAXErrorAPIDisabled)` from the first app. Apps whose on-screen
/// windows are still missing are omitted here; [`crate::uia::tree::list_windows`]
/// reports them.
pub fn all_windows() -> Result<Vec<Ax>, AXError> {
    gather_windows().map(|g| g.windows)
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

#[cfg(test)]
mod window_list_tests {
    use super::*;

    fn sw(pid: i32, layer: i64, on_screen: bool) -> ServerWindow {
        ServerWindow { pid, layer, on_screen }
    }

    #[test]
    fn gui_pids_keep_layer_zero_in_front_to_back_order() {
        let wins = [
            sw(4, 25, true), // menu bar: not a gui pid
            sw(7, 0, false), // off-screen still counts, as before
            sw(7, 0, true),  // duplicate
            sw(9, 0, true),
            sw(3, -1, true), // missing layer stored as -1
        ];
        assert_eq!(gui_pids_from(&wins), vec![7, 9]);
    }

    #[test]
    fn on_screen_normal_count_ignores_other_layers_pids_and_off_screen() {
        let wins = [sw(7, 0, true), sw(7, 0, false), sw(7, 3, true), sw(8, 0, true)];
        assert_eq!(on_screen_normal_count(&wins, 7), 1);
        assert_eq!(on_screen_normal_count(&wins, 8), 1);
        assert_eq!(on_screen_normal_count(&wins, 1), 0);
    }

    #[test]
    fn retries_only_while_ax_is_empty_and_a_window_is_on_screen() {
        assert!(needs_ax_windows_retry(0, 1, 0));
        assert!(needs_ax_windows_retry(0, 1, AX_WINDOWS_RETRY_LIMIT - 1));
        assert!(!needs_ax_windows_retry(0, 1, AX_WINDOWS_RETRY_LIMIT));
        assert!(!needs_ax_windows_retry(2, 1, 0), "AXWindows already returned windows");
        assert!(!needs_ax_windows_retry(0, 0, 0), "nothing on screen to wait for");
    }

    #[test]
    fn an_empty_ax_list_is_unexposed_only_when_the_server_shows_a_window() {
        assert_eq!(window_source(2, 0, 1), WindowSource::Listed);
        assert_eq!(window_source(2, 1, 1), WindowSource::Listed, "a real AXWindows list wins over the probe");
        assert_eq!(window_source(0, 1, 1), WindowSource::Probed);
        assert_eq!(window_source(0, 0, 1), WindowSource::Unexposed { on_screen: 1 });
        assert_eq!(window_source(0, 0, 0), WindowSource::Absent);
    }

    #[test]
    fn the_probe_keeps_main_and_a_distinct_focused_window() {
        let same = |a: &i32, b: &i32| a == b;
        assert_eq!(unique_probe(Some(1), Some(1), same), vec![1]);
        assert_eq!(unique_probe(Some(1), Some(2), same), vec![1, 2]);
        assert_eq!(unique_probe(Some(1), None, same), vec![1]);
        assert_eq!(unique_probe(None::<i32>, Some(2), same), vec![2]);
        assert!(unique_probe(None::<i32>, None, same).is_empty());
    }
}
