//! Live proof for the background click ladder
//! (`ghost_core::uia::patterns::click_background_chain` and
//! `focus_and_activate`) against the web controls that used to fail with
//! "Element not actionable in background mode": a menu button
//! (aria-haspopup drops InvokePattern), an ARIA tab, an ARIA checkbox, a span
//! with a click handler, a text field, and a focusable div that only answers
//! the keyboard.
//!
//! Runs Chromium on a HIDDEN desktop and deactivates its window first, the
//! state a browser on the user's desktop is in while the human works in
//! another app. Never touches the human's desktop, cursor or foreground.
//!
//!   cargo test -p ghost-core --release --test chromium_background_click_ladder -- --ignored --nocapture

#![cfg(windows)]

use ghost_core::desktop::DesktopSession;
use ghost_core::input::BackgroundClicker;
use ghost_core::uia::patterns::{click_background_chain, focus_and_activate};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn first_existing(cands: &[&str]) -> Option<PathBuf> {
    cands.iter().map(PathBuf::from).find(|p| p.exists())
}

/// Nothing may outlive the probe on a desktop nobody can see.
struct Kill(Vec<u32>);
impl Drop for Kill {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = ghost_core::process::kill(*pid);
        }
    }
}

fn title_of(desktop: &DesktopSession, hwnd: isize) -> String {
    desktop
        .windows()
        .unwrap_or_default()
        .into_iter()
        .find(|w| w.hwnd == hwnd)
        .map(|w| w.title)
        .unwrap_or_default()
}

fn wait_title(desktop: &DesktopSession, hwnd: isize, needle: &str, ms: u64) -> String {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let t = title_of(desktop, hwnd);
        if t.contains(needle) || Instant::now() >= deadline {
            return t;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

const PAGE: &str = r#"<!doctype html><title>GBL READY</title>
<style>body{font:22px sans-serif}button,div,span,input{display:block;margin:10px;padding:6px;width:320px}</style>
<button aria-haspopup="menu" aria-expanded="false" onclick="this.setAttribute('aria-expanded','true');document.title='GBL menu'">Menu</button>
<div role="tablist"><div role="tab" aria-selected="true">Tab One</div><div role="tab" aria-selected="false" tabindex="-1" onclick="this.setAttribute('aria-selected','true');document.title='GBL tab'">Tab Two</div></div>
<div role="checkbox" aria-checked="false" tabindex="0" onclick="this.setAttribute('aria-checked','true');document.title='GBL check'">Agree</div>
<span onclick="document.title='GBL span'">Edit services</span>
<input id="em" aria-label="Email">
<div tabindex="0" aria-label="Keyboard only" onkeydown="if(event.key==='Enter')document.title='GBL enter'">Keyboard only</div>
<script>
window.onblur=()=>document.title='GBL BLURRED';
let saw=false;setInterval(()=>{if(!saw&&document.activeElement&&document.activeElement.id==='em'){saw=true;document.title='GBL focus'}},100);
</script>"#;

/// Resolve `name` (optionally narrowed by `role`) in the window and run the
/// pattern ladder on it. Ok(method) or Err(reason).
fn ladder(desktop: &DesktopSession, ch: isize, name: &'static str, role: Option<&'static str>) -> Result<&'static str, String> {
    for _ in 0..6 {
        let r = desktop
            .with_uia(move |tree| {
                let all = tree.find_all_in_hwnd(ch, Some(name), role, 8).ok()?;
                let el = all.into_iter().next()?;
                Some(click_background_chain(&el).map(|m| m.as_str()).map_err(|e| e.to_string()))
            })
            .expect("uia worker");
        if let Some(r) = r {
            return r;
        }
        std::thread::sleep(Duration::from_millis(450));
    }
    Err(format!("{name} not found through UIA"))
}

fn keyboard_rung(desktop: &DesktopSession, ch: isize, name: &'static str) -> Result<&'static str, String> {
    desktop
        .with_uia(move |tree| {
            let all = tree.find_all_in_hwnd(ch, Some(name), None, 8).map_err(|e| e.to_string())?;
            let el = all.into_iter().next().ok_or_else(|| format!("{name} not found"))?;
            focus_and_activate(&el, ch).map(|m| m.as_str()).map_err(|e| e.to_string())
        })
        .expect("uia worker")
}

#[test]
#[ignore]
fn background_click_ladder_reaches_web_controls_without_invoke() {
    let Some(chrome) = first_existing(&[
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ]) else {
        eprintln!("skipped: no Chromium browser installed");
        return;
    };
    let tmp = std::env::temp_dir().join("ghost-click-ladder");
    std::fs::create_dir_all(&tmp).unwrap();
    let page = tmp.join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    let profile = tmp.join("profile");
    let url = format!("file:///{}", page.display().to_string().replace(std::path::MAIN_SEPARATOR, "/"));

    let desktop = DesktopSession::create("click-ladder").expect("hidden desktop");
    let mut kill = Kill(Vec::new());
    let cmd = format!(
        "\"{}\" --user-data-dir=\"{}\" --no-first-run --no-default-browser-check --force-renderer-accessibility \
         --window-size=800,700 \"{url}\"",
        chrome.display(),
        profile.display()
    );
    kill.0.push(desktop.launch(&cmd).expect("launch chromium"));
    let w = desktop.wait_for_window("GBL", 20_000).expect("chromium window with the page");
    let ch = w.hwnd;
    kill.0.push(w.pid);
    std::thread::sleep(Duration::from_millis(1500));

    // Deactivate the window the way the system does when the human activates
    // another app.
    desktop
        .exec(move || unsafe {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{
                SendMessageTimeoutW, SMTO_ABORTIFHUNG, WA_INACTIVE, WM_ACTIVATE, WM_KILLFOCUS, WM_NCACTIVATE,
            };
            let h = HWND(ch as *mut core::ffi::c_void);
            let f = HWND(BackgroundClicker::focused_control(ch) as *mut core::ffi::c_void);
            SendMessageTimeoutW(h, WM_NCACTIVATE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
            SendMessageTimeoutW(h, WM_ACTIVATE, WPARAM(WA_INACTIVE as usize), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
            SendMessageTimeoutW(f, WM_KILLFOCUS, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
        })
        .expect("worker");
    let blurred = wait_title(&desktop, ch, "GBL BLURRED", 4_000);
    assert!(blurred.contains("GBL BLURRED"), "could not blur the page, nothing to prove: {blurred:?}");

    let mut report = Vec::new();
    let mut failures = Vec::new();
    let cases: [(&str, Option<&str>, &str); 4] = [
        ("Menu", Some("button"), "GBL menu"),
        ("Tab Two", Some("tabitem"), "GBL tab"),
        ("Agree", Some("checkbox"), "GBL check"),
        ("Edit services", None, "GBL span"),
    ];
    for (name, role, want) in cases {
        let method = ladder(&desktop, ch, name, role);
        let title = wait_title(&desktop, ch, want, 4_000);
        report.push(format!("{name}: {method:?} -> {title:?}"));
        if method.is_err() || !title.contains(want) {
            failures.push(name);
        }
    }

    // Text field: clicking it means focusing it.
    let m = ladder(&desktop, ch, "Email", Some("edit")).or_else(|_| keyboard_rung(&desktop, ch, "Email"));
    let title = wait_title(&desktop, ch, "GBL focus", 4_000);
    report.push(format!("Email: {m:?} -> {title:?}"));
    if m.is_err() {
        failures.push("Email");
    }

    // A focusable control with no click pattern: the ladder must refuse it and
    // the keyboard rung must deliver Enter to it.
    let refused = ladder(&desktop, ch, "Keyboard only", None);
    let m = keyboard_rung(&desktop, ch, "Keyboard only");
    let title = wait_title(&desktop, ch, "GBL enter", 4_000);
    report.push(format!("Keyboard only: ladder={refused:?} keyboard={m:?} -> {title:?}"));
    if m != Ok("focus_enter") || !title.contains("GBL enter") {
        failures.push("Keyboard only");
    }

    eprintln!("CLICK LADDER (blurred Chromium on a hidden desktop):\n  {}", report.join("\n  "));
    assert!(failures.is_empty(), "these controls were not reached in the background: {failures:?}\n{}", report.join("\n"));
}
