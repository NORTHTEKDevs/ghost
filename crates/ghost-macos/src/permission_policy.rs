//! When macOS may show a TCC dialog, and the text of the error if it is still
//! missing afterwards.
//!
//! Pure data: no process list, no `AX`/`CG` calls. `permissions.rs` reads the
//! real environment and asks the OS. The same rules are unit-tested on every
//! host (this file is compiled into `ghost-cli`'s tests), because `ghost-macos`
//! itself is an empty crate off macOS.

use std::sync::atomic::{AtomicBool, Ordering};

/// The two TCC grants desktop automation needs. Each has its own dialog and
/// its own once-per-process latch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Accessibility,
    ScreenRecording,
}

impl Permission {
    pub fn name(self) -> &'static str {
        match self {
            Self::Accessibility => "Accessibility",
            Self::ScreenRecording => "Screen Recording",
        }
    }

    /// The pane under Privacy & Security. Sonoma and later name the capture
    /// grant "Screen & System Audio Recording"; that is the row the user has
    /// to toggle, including on older systems where the row is the same list.
    pub fn settings_pane(self) -> &'static str {
        match self {
            Self::Accessibility => "Accessibility",
            Self::ScreenRecording => "Screen & System Audio Recording",
        }
    }
}

/// `System Settings → Privacy & Security → <pane>`.
pub fn settings_path(kind: Permission) -> String {
    format!(
        "System Settings → Privacy & Security → {}",
        kind.settings_pane()
    )
}

/// Facts about this process that decide whether a dialog can be answered.
/// A dialog that nobody can click blocks the process, so every one of these
/// has to allow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptEnv {
    pub ci: bool,
    pub explicit_suppress: bool,
    pub ssh: bool,
    pub gui_session: bool,
    pub cargo_test: bool,
}

impl PromptEnv {
    pub fn allows_prompt(self) -> bool {
        self.gui_session && !self.ci && !self.explicit_suppress && !self.ssh && !self.cargo_test
    }
}

/// `CI=true` and `GHOST_NO_PERMISSION_PROMPT=1` suppress. Empty, `0`, `false`,
/// `off` and `no` do not, so a runner can opt back in.
pub fn flag_suppresses(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => false,
        Some(v) => !matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
    }
}

/// Cargo writes test executables to `target/.../deps/<name>-<hex>`. A normal
/// `ghost` or `ghost-mcp` binary does not live there, so this is how a
/// dependent crate's tests stay silent: `cfg(test)` is not set on `ghost-macos`
/// when those crates compile it as a library.
pub fn exe_looks_like_cargo_test(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let mut parts = path.rsplit('/');
    let Some(name) = parts.next() else {
        return false;
    };
    let Some(dir) = parts.next() else {
        return false;
    };
    if dir != "deps" {
        return false;
    }
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    let Some((_, suffix)) = stem.rsplit_once('-') else {
        return false;
    };
    suffix.len() >= 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Once-per-process latch. The first missing grant may ask; a grant that is
/// already present, or a caller that must not show UI, does not use up that
/// ask.
pub struct PromptGate {
    prompted: AtomicBool,
}

impl PromptGate {
    pub const fn new() -> Self {
        Self {
            prompted: AtomicBool::new(false),
        }
    }

    pub fn prompted(&self) -> bool {
        self.prompted.load(Ordering::Acquire)
    }

    /// `true` only for the call that should invoke the OS prompt.
    pub fn claim(&self, missing: bool, prompts_allowed: bool) -> bool {
        if !missing || !prompts_allowed {
            return false;
        }
        !self.prompted.swap(true, Ordering::AcqRel)
    }
}

/// Outermost `Something.app` on `path`. A nested helper
/// (`Cursor.app/.../Cursor Helper.app`) is not the row in System Settings;
/// the outer bundle is.
pub fn app_bundle_name(path: &str) -> Option<&str> {
    let marker = path
        .find(".app/")
        .or_else(|| path.strip_suffix(".app").map(|prefix| prefix.len()))?;
    let start = path[..marker]
        .rfind(['/', '\\'])
        .map(|i| i + 1)
        .unwrap_or(0);
    let name = &path[start..marker];
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// The `.app` that owns this process, walking from the binary up through its
/// parents. Shells (`/bin/zsh`) are skipped; the first bundle is the host
/// System Settings lists.
pub fn responsible_app<'a, I>(paths_from_self: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    paths_from_self.into_iter().find_map(app_bundle_name)
}

/// Bundle folder `iTerm.app` is listed in System Settings as iTerm2.
pub fn settings_list_name(bundle: &str) -> &str {
    match bundle {
        "iTerm" => "iTerm2",
        other => other,
    }
}

/// What to print when `kind` is still missing. `host` is the app to toggle
/// (`Terminal`, `Cursor`, …); `None` names the examples instead of guessing.
pub fn missing_permission_message(
    kind: Permission,
    consequence: &str,
    host: Option<&str>,
) -> String {
    let target = host.unwrap_or("the app that launched this process");
    format!(
        "macOS {perm} permission is not granted ({consequence}). Grant {perm} to {target} in \
         {path}, then restart {target}. The toggle belongs to the host that launched Ghost \
         (Terminal, iTerm2, Cursor, VS Code, or the Ghost binary), not to a shell inside that host.",
        perm = kind.name(),
        path = settings_path(kind),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn env(gui: bool, ci: bool, ssh: bool, explicit: bool, cargo_test: bool) -> PromptEnv {
        PromptEnv {
            ci,
            explicit_suppress: explicit,
            ssh,
            gui_session: gui,
            cargo_test,
        }
    }

    #[test]
    fn a_local_gui_session_may_prompt() {
        assert!(env(true, false, false, false, false).allows_prompt());
    }

    #[test]
    fn tests_ci_ssh_headless_and_an_explicit_opt_out_do_not_prompt() {
        assert!(!env(true, true, false, false, false).allows_prompt(), "CI");
        assert!(!env(true, false, true, false, false).allows_prompt(), "ssh");
        assert!(
            !env(true, false, false, true, false).allows_prompt(),
            "explicit"
        );
        assert!(
            !env(true, false, false, false, true).allows_prompt(),
            "cargo test"
        );
        assert!(
            !env(false, false, false, false, false).allows_prompt(),
            "no window server"
        );
    }

    #[test]
    fn only_a_real_opt_out_flag_suppresses() {
        assert!(!flag_suppresses(None));
        assert!(!flag_suppresses(Some("")));
        assert!(!flag_suppresses(Some("0")));
        assert!(!flag_suppresses(Some("false")));
        assert!(!flag_suppresses(Some("OFF")));
        assert!(!flag_suppresses(Some("no")));
        assert!(flag_suppresses(Some("1")));
        assert!(flag_suppresses(Some("true")));
        assert!(flag_suppresses(Some("yes")));
    }

    #[test]
    fn cargo_test_binaries_live_in_deps_with_a_hash() {
        assert!(exe_looks_like_cargo_test(
            "/Users/me/ghost/target/debug/deps/ghost_macos-0123abcd0123abcd"
        ));
        assert!(exe_looks_like_cargo_test(
            "/Users/me/ghost/target/debug/deps/reset_needs_a_human-deadbeefdeadbeef.exe"
        ));
        assert!(!exe_looks_like_cargo_test("/usr/local/bin/ghost"));
        assert!(!exe_looks_like_cargo_test(
            "/Users/me/ghost/target/debug/ghost"
        ));
        assert!(!exe_looks_like_cargo_test(
            "/Users/me/ghost/target/debug/deps/ghost"
        ));
        assert!(!exe_looks_like_cargo_test(
            "/tmp/deps/debug/ghost-0123abcd0123abcd"
        ));
    }

    #[test]
    fn the_prompt_is_claimed_once_and_only_when_it_would_be_shown() {
        let gate = PromptGate::new();
        assert!(!gate.claim(false, true), "an existing grant must not ask");
        assert!(
            !gate.prompted(),
            "not asking must not use up the one prompt"
        );
        assert!(!gate.claim(true, false), "a suppressed caller must not ask");
        assert!(!gate.prompted());
        assert!(gate.claim(true, true), "the first missing grant asks");
        assert!(gate.prompted());
        assert!(
            !gate.claim(true, true),
            "a second call in this process must not ask again"
        );
    }

    #[test]
    fn concurrent_callers_claim_the_prompt_once() {
        let gate = Arc::new(PromptGate::new());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let gate = Arc::clone(&gate);
                std::thread::spawn(move || gate.claim(true, true))
            })
            .collect();
        let claims = threads.into_iter().map(|t| t.join().expect("thread")).filter(|won| *won).count();
        assert_eq!(claims, 1);
        assert!(gate.prompted());
    }

    #[test]
    fn the_outer_app_bundle_is_the_toggle_not_a_nested_helper_or_a_shell() {
        assert_eq!(
            app_bundle_name("/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal"),
            Some("Terminal")
        );
        assert_eq!(
            app_bundle_name(
                "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper"
            ),
            Some("Cursor")
        );
        assert_eq!(
            app_bundle_name("/Applications/Visual Studio Code.app/Contents/MacOS/Code"),
            Some("Visual Studio Code")
        );
        assert_eq!(
            app_bundle_name("/Applications/iTerm.app/Contents/MacOS/iTerm2"),
            Some("iTerm")
        );
        assert_eq!(app_bundle_name("/Applications/Ghost.app"), Some("Ghost"));
        assert_eq!(app_bundle_name("/opt/homebrew/bin/ghost"), None);
        assert_eq!(settings_list_name("iTerm"), "iTerm2");
        assert_eq!(settings_list_name("Terminal"), "Terminal");

        let from_a_shell = [
            "/usr/local/bin/ghost",
            "/bin/zsh",
            "/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal",
        ];
        assert_eq!(responsible_app(from_a_shell), Some("Terminal"));

        let from_cursor = [
            "/Users/a/.local/bin/ghost-mcp",
            "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper",
        ];
        assert_eq!(responsible_app(from_cursor), Some("Cursor"));
    }

    #[test]
    fn the_message_names_the_permission_the_pane_and_the_host() {
        let accessibility = missing_permission_message(
            Permission::Accessibility,
            "element discovery and actions fail with kAXErrorAPIDisabled",
            Some("Terminal"),
        );
        assert!(accessibility.contains("Accessibility"), "{accessibility}");
        assert!(
            !accessibility.contains("Screen Recording"),
            "{accessibility}"
        );
        assert!(
            accessibility.contains(&settings_path(Permission::Accessibility)),
            "{accessibility}"
        );
        assert!(
            accessibility.contains("System Settings → Privacy & Security → Accessibility"),
            "{accessibility}"
        );
        assert!(
            accessibility.contains("Grant Accessibility to Terminal"),
            "{accessibility}"
        );
        assert!(
            accessibility.contains("restart Terminal"),
            "{accessibility}"
        );
        assert!(
            accessibility.contains("kAXErrorAPIDisabled"),
            "{accessibility}"
        );
        for host in ["Terminal", "iTerm2", "Cursor", "VS Code", "Ghost binary"] {
            assert!(
                accessibility.contains(host),
                "{host} missing from {accessibility}"
            );
        }
        assert!(accessibility.contains("not to a shell"), "{accessibility}");

        let screen = missing_permission_message(
            Permission::ScreenRecording,
            "a capture would show only the wallpaper",
            Some("Cursor"),
        );
        assert!(screen.contains("Screen Recording"), "{screen}");
        assert!(
            screen
                .contains("System Settings → Privacy & Security → Screen & System Audio Recording"),
            "{screen}"
        );
        assert!(
            screen.contains("Grant Screen Recording to Cursor"),
            "{screen}"
        );
        assert!(screen.contains("restart Cursor"), "{screen}");
        assert!(screen.contains("wallpaper"), "{screen}");
        assert!(!screen.contains("kAXErrorAPIDisabled"), "{screen}");

        let unknown =
            missing_permission_message(Permission::Accessibility, "input would be dropped", None);
        assert!(
            unknown.contains("the app that launched this process"),
            "{unknown}"
        );
        assert!(
            unknown.contains("restart the app that launched this process"),
            "{unknown}"
        );
    }

    /// The OS calls and the doctor command stay wired to this policy. The
    /// strings are the symbols; a comment that merely mentions them is not a
    /// substitute for the `extern` and the call.
    #[test]
    fn the_prompts_are_wired_to_doctor_and_the_entry_points() {
        let ask = include_str!("permissions.rs");
        assert!(ask.contains("fn AXIsProcessTrustedWithOptions"), "{ask}");
        assert!(ask.contains("kAXTrustedCheckOptionPrompt"), "{ask}");
        assert!(ask.contains("fn CGRequestScreenCaptureAccess"), "{ask}");
        assert!(ask.contains("screen_capture_trusted()"), "{ask}");
        assert!(ask.contains("fn prompt_for_accessibility"), "{ask}");
        assert!(ask.contains("fn prompt_for_screen_recording"), "{ask}");
        assert!(ask.contains("fn accessibility_denied"), "{ask}");
        assert!(ask.contains("fn screen_recording_denied"), "{ask}");

        let ax = include_str!("uia/ax.rs");
        assert!(ax.contains("prompt_for_accessibility()"), "{ax}");
        let input = include_str!("input/cg.rs");
        assert!(input.contains("prompt_for_accessibility()"), "{input}");
        let display = include_str!("capture/display.rs");
        assert!(
            display.contains("fn CGPreflightScreenCaptureAccess"),
            "{display}"
        );
        assert!(
            display.contains("prompt_for_screen_recording()"),
            "{display}"
        );

        let doctor = include_str!("../../ghost-cli/src/doctor.rs");
        assert!(doctor.contains("prompt_for_accessibility()"), "{doctor}");
        assert!(doctor.contains("prompt_for_screen_recording()"), "{doctor}");
    }
}
