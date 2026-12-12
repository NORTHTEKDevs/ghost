//! macOS privacy prompts for Accessibility and Screen Recording.
//!
//! The grant belongs to the app that launched this process (Terminal, iTerm2,
//! Cursor, VS Code, or a Ghost app bundle), not to the `ghost` binary and not
//! to the shell inside that app. macOS only lists the app in Privacy &
//! Security after the process asks, so the first action that needs a missing
//! grant, and `ghost doctor` (the first-time check), asks once.
//! Asking again on every tool call would stack dialogs, so each grant has a
//! process-lifetime latch.
//!
//! Nothing here asks in a context where the dialog cannot be clicked: this
//! crate's own tests (`cfg(test)`), any other crate's cargo test binary, CI,
//! an explicit `GHOST_NO_PERMISSION_PROMPT` or `GHOST_HEADLESS`, an SSH
//! session, or a process with no GUI login session. Those paths still return
//! the written instruction.

use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use std::sync::OnceLock;

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};

use crate::permission_policy::{
    exe_looks_like_cargo_test, flag_suppresses, missing_permission_message, responsible_app,
    settings_list_name, Permission, PromptEnv, PromptGate,
};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    // The constant's name is Apple's, not Rust's.
    #[allow(non_upper_case_globals)]
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
}

extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut c_char, buffersize: u32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, buffersize: i32) -> i32;
}

/// `PROC_PIDT_SHORTBSDINFO`. Only the parent pid (the second `u32`) is read.
const PROC_PIDT_SHORTBSDINFO: i32 = 13;

#[repr(C)]
struct ProcBsdShortInfo {
    _pid: u32,
    ppid: u32,
    _rest: [u8; 56],
}

const _: () = assert!(std::mem::size_of::<ProcBsdShortInfo>() == 64);

static ACCESSIBILITY: PromptGate = PromptGate::new();
static SCREEN_RECORDING: PromptGate = PromptGate::new();

fn prompts_allowed_now() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        // This crate's unit tests compile the prompt functions in. Returning
        // here, before any TCC call, is what keeps `cargo test` from opening
        // a dialog. Other crates' tests are caught by the exe-path check.
        if cfg!(test) {
            return false;
        }
        prompt_env().allows_prompt()
    })
}

fn env_flag(name: &str) -> bool {
    flag_suppresses(std::env::var(name).ok().as_deref())
}

fn ssh_session() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some())
}

fn prompt_env() -> PromptEnv {
    let ci = env_flag("CI") || env_flag("GITHUB_ACTIONS");
    let explicit_suppress = env_flag("GHOST_NO_PERMISSION_PROMPT") || env_flag("GHOST_HEADLESS");
    let ssh = ssh_session();
    let cargo_test = std::env::current_exe()
        .ok()
        .is_some_and(|path| exe_looks_like_cargo_test(&path.to_string_lossy()));
    // The session dictionary is itself a window-server call. Skip it when the
    // process is already not allowed to ask.
    let gui_session = if ci || explicit_suppress || ssh || cargo_test {
        false
    } else {
        gui_session_present()
    };
    PromptEnv {
        ci,
        explicit_suppress,
        ssh,
        gui_session,
        cargo_test,
    }
}

/// A console login can show a dialog. SSH and launchd agents get `NULL`.
fn gui_session_present() -> bool {
    // SAFETY: returns a +1 dictionary, or null when this process has no GUI
    // session. It does not prompt.
    let raw = unsafe { CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        return false;
    }
    // SAFETY: non-null +1 reference from a Copy function; dropped here.
    drop(unsafe { CFType::wrap_under_create_rule(raw) });
    true
}

/// The executable path of process `pid`, `None` when it is gone or not ours to read.
pub(crate) fn pid_path(pid: i32) -> Option<String> {
    let mut buf = [0 as c_char; 4096];
    // SAFETY: `buf` is a valid writable buffer of the length we pass. The
    // kernel writes a path and a trailing NUL, and returns the length.
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let n = n as usize;
    if n >= buf.len() {
        return None;
    }
    // SAFETY: `proc_pidpath` nul-terminates within `buf` on success.
    let text = unsafe { CStr::from_ptr(buf.as_ptr()) };
    text.to_str()
        .ok()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parent_pid(pid: i32) -> Option<i32> {
    let mut info = std::mem::MaybeUninit::<ProcBsdShortInfo>::zeroed();
    // SAFETY: `info` is zeroed and we pass its size. On a short or failed
    // read the return value is below the parent-pid field and we discard it.
    let wrote = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr() as *mut c_void,
            std::mem::size_of::<ProcBsdShortInfo>() as i32,
        )
    };
    if wrote < 8 {
        return None;
    }
    // SAFETY: the buffer was zeroed, and the kernel wrote at least the pid
    // and ppid (8 bytes) that we are about to read.
    let info = unsafe { info.assume_init() };
    let parent = info.ppid as i32;
    if parent <= 0 {
        None
    } else {
        Some(parent)
    }
}

/// The app System Settings will list for this process, if we can see one.
fn detected_host() -> Option<String> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        paths.push(exe.to_string_lossy().into_owned());
    }
    let mut pid = std::process::id() as i32;
    for _ in 0..8 {
        if let Some(path) = pid_path(pid) {
            if paths.last().map(String::as_str) != Some(path.as_str()) {
                paths.push(path);
            }
        }
        match parent_pid(pid) {
            Some(parent) if parent > 1 && parent != pid => pid = parent,
            _ => break,
        }
    }
    let bundle = responsible_app(paths.iter().map(String::as_str))?;
    let name = settings_list_name(bundle);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Show the Accessibility dialog if this process is untrusted and a person
/// can answer. At most once. `AXIsProcessTrustedWithOptions` with
/// `kAXTrustedCheckOptionPrompt = kCFBooleanTrue` (`CFBoolean::true_value()`).
pub fn prompt_for_accessibility() {
    if !prompts_allowed_now() || ACCESSIBILITY.prompted() {
        return;
    }
    if crate::uia::ax::is_trusted() {
        return;
    }
    if !ACCESSIBILITY.claim(true, true) {
        return;
    }
    let _ = request_accessibility_prompt();
}

fn request_accessibility_prompt() -> bool {
    // SAFETY: the constant is a process-lifetime CFString. `wrap_under_get_rule`
    // retains it for the local wrapper and releases that retain on drop; the
    // system object stays.
    let key_ref = unsafe { kAXTrustedCheckOptionPrompt };
    if key_ref.is_null() {
        return false;
    }
    let key = unsafe { CFString::wrap_under_get_rule(key_ref) };
    // kCFBooleanTrue. The option is the prompt, not a silent re-check
    // (`AXIsProcessTrusted` is that, and it never registers the app).
    let value = CFBoolean::true_value();
    let options = CFDictionary::from_CFType_pairs(&[(key, value)]);
    // SAFETY: `options` is a live dictionary for this call. The function may
    // block until the dialog is dismissed. Callers only reach it once per
    // process, and only when prompting is allowed.
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

/// `CGPreflightScreenCaptureAccess`, then `CGRequestScreenCaptureAccess` when
/// the grant is missing. At most once. The preflight is
/// [`crate::capture::display::screen_capture_trusted`]; it never prompts.
pub fn prompt_for_screen_recording() {
    if !prompts_allowed_now() || SCREEN_RECORDING.prompted() {
        return;
    }
    if crate::capture::display::screen_capture_trusted() {
        return;
    }
    if !SCREEN_RECORDING.claim(true, true) {
        return;
    }
    // SAFETY: may block on the system dialog. Only reached when the preflight
    // above reported the grant missing, and only once per process.
    unsafe { CGRequestScreenCaptureAccess() };
}

pub fn accessibility_denied(consequence: &str) -> String {
    missing_permission_message(
        Permission::Accessibility,
        consequence,
        detected_host().as_deref(),
    )
}

pub fn screen_recording_denied() -> String {
    missing_permission_message(
        Permission::ScreenRecording,
        "a capture would show only the wallpaper",
        detected_host().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        prompt_for_accessibility, prompt_for_screen_recording, ACCESSIBILITY, SCREEN_RECORDING,
    };

    /// If this opened a dialog, `cargo test` would block. The guard is
    /// `cfg(test)`, before either TCC call, so the latch is not even armed.
    #[test]
    fn unit_tests_do_not_ask_the_system() {
        prompt_for_accessibility();
        prompt_for_screen_recording();
        prompt_for_accessibility();
        prompt_for_screen_recording();
        assert!(!ACCESSIBILITY.prompted());
        assert!(!SCREEN_RECORDING.prompted());
    }

    #[test]
    fn naming_the_host_does_not_panic_when_the_process_list_is_readable() {
        let host = super::detected_host();
        if let Some(name) = &host {
            assert!(!name.is_empty(), "{name}");
        }
    }
}
