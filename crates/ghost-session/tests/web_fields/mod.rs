//! Shared harness for the live web-field tests: a throwaway Chrome that Ghost
//! launches itself (temp profile, windowed) showing `fixtures/fields.html`.
//! Ground truth is the page's own JavaScript, `window.snap(id)`: the DOM value
//! and how many `input` events the page received.
//!
//! SAFETY: a test only ever acts on the browser it launched, by pid. `guard`
//! panics, before anything is posted, unless that pid is alive and owns the
//! focused window; the browser and its profile are removed on `Drop`.
#![allow(dead_code)]

use ghost_browser::{Browser, LaunchMode, LaunchOptions, Tab};
use ghost_macos::system::{foreground_window, window_pid};
use ghost_macos::uia::ax::Ax;
use ghost_macos::uia::element::UiaElement;
use ghost_macos::uia::{list_windows, UiaTree};
use serde_json::Value;
use std::time::{Duration, Instant};

/// (element id in the page, accessible name)
pub const FIELDS: [(&str, &str); 6] = [
    ("t", "TextInput"),
    ("p", "PasswordInput"),
    ("ta", "TextAreaField"),
    ("ce", "EditableDiv"),
    ("fi", "FrameInput"),
    ("rc", "ControlledInput"),
];

pub fn n_iter() -> usize {
    std::env::var("GHOST_LIVE_N").ok().and_then(|s| s.parse().ok()).unwrap_or(10)
}

pub fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub struct Web {
    pub rt: tokio::runtime::Runtime,
    pub browser: Browser,
    pub tab: Tab,
    pub pid: u32,
    pub profile: std::path::PathBuf,
    pub hwnd: isize,
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.rt.block_on(self.browser.close());
        // Belt and braces: signal only OUR pid, never a process by name.
        // SAFETY: kill(2) with a pid we launched.
        unsafe { libc::kill(self.pid as i32, libc::SIGTERM) };
        sleep(500);
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

impl Web {
    /// Launch Chrome on `fields.html` and wait until its window is listed. No
    /// accessibility switch is set: that is what the tests are about.
    pub fn launch() -> Web {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let profile = std::env::temp_dir().join(format!("ghost-web-profile-{}-{}", std::process::id(), Instant::now().elapsed().as_nanos()));
        let opts = LaunchOptions {
            mode: LaunchMode::Windowed,
            user_data_dir: profile.clone(),
            extra_args: vec!["--window-position=120,120".into(), "--window-size=900,800".into()],
            ..LaunchOptions::default()
        };
        let browser = rt.block_on(Browser::launch(&opts)).expect("launch Chrome");
        let pid = browser.pid();
        let tabs = rt.block_on(browser.tabs()).unwrap();
        let tab = rt.block_on(browser.tab(&tabs[0].target_id)).unwrap();
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fields.html");
        rt.block_on(tab.navigate(&format!("file://{}", page.display()), 15000)).unwrap();
        rt.block_on(tab.wait_for_selector("#t", 10000)).unwrap();
        let mut w = Web { rt, browser, tab, pid, profile, hwnd: 0 };
        let t0 = Instant::now();
        let mut unexposed = None;
        loop {
            let ws = list_windows().unwrap();
            if let Some(x) = ws.iter().find(|x| x.pid == pid && x.name.contains("Ghost Fields")) {
                w.hwnd = x.hwnd;
                break;
            }
            if let Some(msg) = ghost_macos::uia::tree::unexposed_for_pid(&ws, pid) {
                unexposed = Some(msg.to_string());
            }
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "Chrome's window never listed (pid {pid}){}",
                unexposed.as_deref().map(|m| format!("; {m}")).unwrap_or_default()
            );
            sleep(100);
        }
        w
    }

    pub fn ev(&self, js: &str) -> Value {
        self.rt.block_on(self.tab.eval(js)).unwrap_or(Value::Null)
    }

    /// What the page itself holds for field `id`: `{dom, n, last, active}`.
    pub fn snap(&self, id: &str) -> Value {
        self.ev(&format!("window.snap({id:?})"))
    }

    pub fn reset(&self) {
        self.ev("window.resetAll()");
    }

    /// Ghost's own lookup of the field named `name`, by the `edit` role.
    pub fn find(&self, name: &str) -> Option<UiaElement> {
        UiaTree::new().unwrap().find_all_in_hwnd(self.hwnd, Some(name), Some("edit"), 8).ok()?.into_iter().next()
    }

    /// Raise OUR browser only, by pid, and wait until it owns the focused window.
    pub fn raise(&self) {
        let app = Ax::app(self.pid as i32).expect("the browser's AX app element");
        let _ = app.set_bool("AXFrontmost", true);
        if let Some(win) = ghost_macos::uia::ax::resolve_window(self.hwnd) {
            let _ = win.perform("AXRaise");
            let _ = win.set_bool("AXMain", true);
        }
        let t0 = Instant::now();
        while window_pid(foreground_window()) != self.pid && t0.elapsed() < Duration::from_secs(5) {
            sleep(100);
        }
    }

    /// Whether the page's own script received `text` through an `input` event on field `id`.
    pub fn page_saw(&self, id: &str, text: &str) -> bool {
        let s = self.snap(id);
        s["n"].as_u64().unwrap_or(0) > 0 && s["last"].as_str() == Some(text)
    }

    /// Panic unless our browser is alive and owns the focused window.
    pub fn guard(&self, what: &str) {
        // SAFETY: signal 0 only checks that the pid exists.
        assert_eq!(unsafe { libc::kill(self.pid as i32, 0) }, 0, "ABORT {what}: pid {} is dead", self.pid);
        // pid 0 is "no focused window known", transient right after a focus change.
        let t0 = Instant::now();
        let fpid = loop {
            let f = window_pid(foreground_window());
            if f != 0 || t0.elapsed() > Duration::from_millis(1500) {
                break f;
            }
            sleep(25);
        };
        assert_eq!(fpid, self.pid, "ABORT {what}: the focused window is pid {fpid}, not our browser {}", self.pid);
    }
}

