//! Shared harness for the live field tests: launches `testapp/SecureApp.swift`
//! and reads its ground truth.
//!
//! SecureApp writes the real `stringValue` of each field, the first responder
//! and the Secure Event Input state to a JSON file every 20 ms, so a test
//! compares what Ghost reports with what the app actually holds, not with what
//! the accessibility tree says. Set `GHOST_SECURE_APP` (or `SECURE_APP`) to a
//! prebuilt binary to skip `swiftc`.
//!
//! SAFETY: a test only ever acts on the child it launched. [`App::guard`]
//! panics, before anything is posted, unless that pid is alive and owns the
//! focused window; `Drop` kills only that pid.
#![allow(dead_code)]

#[path = "../../../ghost-session/tests/secure_app_path.rs"]
mod secure_app_path;

use ghost_macos::system::{foreground_window, window_pid};
use ghost_macos::uia::element::UiaElement;
use ghost_macos::uia::{list_windows, UiaTree};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub const SAMPLES: [&str; 2] = ["Dummy-Pass-123!", "pässwörd 日本語 😀 👨\u{200d}👩\u{200d}👧"];

pub fn n_iter() -> usize {
    std::env::var("GHOST_LIVE_N").ok().and_then(|s| s.parse().ok()).unwrap_or(10)
}

pub fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub struct App {
    pub child: Child,
    pub hwnd: isize,
    pub truth: std::path::PathBuf,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.truth);
    }
}

impl App {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Abort (the panic makes `Drop` kill only our child) unless the target is
    /// alive and owns the focused window.
    pub fn guard(&mut self, what: &str) {
        assert!(self.child.try_wait().unwrap().is_none(), "ABORT {what}: target pid {} is dead", self.pid());
        let fpid = window_pid(foreground_window());
        assert_eq!(fpid, self.pid(), "ABORT {what}: the focused window belongs to pid {fpid}, not our test app {}", self.pid());
    }

    pub fn truth(&self) -> serde_json::Value {
        for _ in 0..50 {
            if let Ok(v) = std::fs::read_to_string(&self.truth).map_err(drop).and_then(|s| serde_json::from_str(&s).map_err(drop)) {
                return v;
            }
            sleep(10);
        }
        panic!("SecureApp wrote no truth file");
    }

    pub fn t(&self, key: &str) -> String {
        self.truth()[key].as_str().unwrap_or("").to_string()
    }

    /// Whether Secure Event Input is on in the app right now.
    pub fn sei(&self) -> bool {
        self.truth()["sei"].as_bool().unwrap_or(false)
    }

    pub fn field(&self, label: &str) -> UiaElement {
        let tree = UiaTree::new().unwrap();
        tree.find_all_in_hwnd(self.hwnd, Some(label), Some("edit"), 8)
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("no edit named {label}"))
    }

    /// Poll the truth file until `done` holds or `max_ms` passes; returns the last value.
    pub fn wait_truth(&self, key: &str, done: impl Fn(&str) -> bool, max_ms: u64) -> String {
        let t0 = Instant::now();
        loop {
            let v = self.t(key);
            if done(&v) || t0.elapsed() > Duration::from_millis(max_ms) {
                return v;
            }
            sleep(10);
        }
    }

    /// Focus `label`'s field and empty it, so each iteration starts equal.
    pub fn reset(&mut self, label: &str) {
        self.guard("reset");
        self.field(label).set_focus().expect("AXFocused");
        self.wait_truth("focus", |v| v == label.to_lowercase(), 500);
        self.guard("reset clear");
        ghost_macos::input::keyboard::clear_focused_field().expect("clear_focused_field");
        let v = self.wait_truth(&label.to_lowercase(), |v| v.is_empty(), 400);
        assert!(v.is_empty(), "reset failed for {label}: {v:?}");
    }
}

fn build_app() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("GHOST_SECURE_APP").or_else(|| std::env::var_os("SECURE_APP")) {
        return p.into();
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = secure_app_path::secure_app_swift(manifest);
    assert!(
        src.is_file(),
        "SecureApp.swift not found at {} (CARGO_MANIFEST_DIR is {})",
        src.display(),
        manifest.display()
    );
    let out = std::env::temp_dir().join("ghost-macos-SecureApp");
    let st = Command::new("swiftc").arg("-O").arg(&src).arg("-o").arg(&out).status().expect("swiftc (Xcode) is required");
    assert!(st.success(), "swiftc failed");
    out
}

/// Launch SecureApp with its focus on the secure field or the plain one, and
/// with or without an Edit > Select All menu. Returns once it is frontmost.
pub fn launch(menu: bool, focus_secure: bool) -> App {
    let truth = std::env::temp_dir().join(format!("ghost-secure-truth-{}.json", std::process::id()));
    let child = Command::new(build_app())
        .arg(&truth)
        .arg(if menu { "menu" } else { "nomenu" })
        .arg(if focus_secure { "secure" } else { "plain" })
        .spawn()
        .expect("launch SecureApp");
    // `App`'s Drop kills and reaps the child on every path, including a panic.
    let mut app = App { child, hwnd: 0, truth };
    let t0 = Instant::now();
    let mut unexposed = None;
    loop {
        let ws = list_windows().unwrap_or_else(|e| panic!("cannot list windows: {e}"));
        if let Some(w) = ws.iter().find(|w| w.name == "Secure Test" && w.pid == app.pid()) {
            app.hwnd = w.hwnd;
            break;
        }
        if let Some(msg) = ghost_macos::uia::tree::unexposed_for_pid(&ws, app.pid()) {
            unexposed = Some(msg.to_string());
        }
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "SecureApp window never appeared{}",
            unexposed.as_deref().map(|m| format!("; {m}")).unwrap_or_default()
        );
        sleep(100);
    }
    let t1 = Instant::now();
    while !(window_pid(foreground_window()) == app.pid() && app.t("focus") != "other") {
        assert!(t1.elapsed() < Duration::from_secs(10), "SecureApp never became frontmost (is another app holding focus?)");
        sleep(100);
    }
    sleep(300);
    app
}
