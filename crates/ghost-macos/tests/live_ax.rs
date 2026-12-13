//! Live macOS Accessibility tests against a real AppKit application.
//!
//! These are `#[ignore]`d so a normal `cargo test` stays fast and desktop-free.
//! Run them on a Mac, in a desktop session:
//! `cargo test -p ghost-macos --test live_ax -- --ignored --nocapture --test-threads=1`
//!
//! macOS attaches the permissions to the app that launched `cargo` (the
//! terminal or MCP host), not to the test binary. Accessibility is required by
//! every test here; Screen Recording only by [`captures_the_screen`]. Without
//! Accessibility the tests fail with the OS's own `kAXErrorAPIDisabled`.
//!
//! The target is `testapp/InvoiceApp.swift`, a small AppKit app that mirrors the
//! README demo: an Invoice field, an Approve button and an "Approval status"
//! label. The tests compile it with `swiftc`; set `GHOST_LIVE_APP` to use a
//! prebuilt binary and `GHOST_LIVE_N` to change the iteration count.

#![cfg(target_os = "macos")]

use ghost_macos::system::{cursor_pos, foreground_window};
use ghost_macos::uia::element::UiaElement;
use ghost_macos::uia::{patterns, UiaTree};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct App {
    child: Child,
    hwnd: isize,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn build_app() -> std::path::PathBuf {
    // GHOST_LIVE_APP: a prebuilt InvoiceApp (for a Mac without Xcode).
    if let Some(p) = std::env::var_os("GHOST_LIVE_APP") {
        return p.into();
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testapp/InvoiceApp.swift");
    let out = std::env::temp_dir().join("ghost-macos-InvoiceApp");
    let st = Command::new("swiftc")
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&out)
        .status()
        .expect("swiftc (Xcode) is required");
    assert!(st.success(), "swiftc failed");
    out
}

fn launch() -> App {
    let bin = build_app();
    // `App`'s Drop kills and reaps the child on every path, including a panic.
    let mut app = App { child: Command::new(bin).spawn().expect("launch InvoiceApp"), hwnd: 0 };
    let t0 = Instant::now();
    let mut unexposed = None;
    loop {
        let ws = ghost_macos::uia::list_windows().unwrap_or_else(|e| panic!("cannot list windows: {e}"));
        if let Some(w) = ws.iter().find(|w| w.name == "Invoice Approval" && w.pid == app.child.id()) {
            app.hwnd = w.hwnd;
            return app;
        }
        if let Some(msg) = ghost_macos::uia::tree::unexposed_for_pid(&ws, app.child.id()) {
            unexposed = Some(msg.to_string());
        }
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "InvoiceApp window never appeared{}",
            unexposed.as_deref().map(|m| format!("; {m}")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn find(app: &App, name: &str, role: &str) -> UiaElement {
    let tree = UiaTree::new().unwrap();
    tree.find_all_in_hwnd(app.hwnd, Some(name), Some(role), 8)
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no {role} named {name}"))
}

/// Re-read from a FRESH element lookup, not from the handle we acted on.
fn reread(app: &App, name: &str, role: &str) -> String {
    find(app, name, role).value_text().unwrap_or_default()
}

/// Act, then re-read and compare: `true` only if the field really holds `text`.
fn type_verified(app: &App, text: &str) -> Result<bool, ghost_macos::error::CoreError> {
    patterns::set_value(&find(app, "Invoice", "edit"), text)?;
    Ok(reread(app, "Invoice", "edit") == text)
}

/// Press, then poll the Status field for `expect`; `true` only if it appears.
fn press_verified(app: &App, expect: &str) -> Result<bool, ghost_macos::error::CoreError> {
    patterns::invoke(&find(app, "Approve", "button"))?;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        if reread(app, "Approval status", "text").contains(expect) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn discovers_acts_and_verifies_on_an_appkit_app() {
    let n: usize = std::env::var("GHOST_LIVE_N").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let app = launch();

    // Discovery returns the same ElementDescriptor shape as the other engines.
    let tree = UiaTree::new().unwrap();
    let described = tree.describe_screen(Some("Invoice Approval")).unwrap();
    println!("LIVE describe: {} interactive elements", described.len());
    for d in &described {
        println!(
            "LIVE   role={:<8} name={:<10} rect=({},{},{},{}) enabled={}",
            d.role, d.name, d.left, d.top, d.right, d.bottom, d.enabled
        );
    }
    assert!(described.iter().any(|d| d.role == "edit" && d.name == "Invoice"));
    assert!(described.iter().any(|d| d.role == "button" && d.name == "Approve"));

    // Act and verify N times, watching the foreground window and the pointer.
    let (fg0, cur0) = (foreground_window(), cursor_pos());
    let (mut t_type, mut t_press) = (Vec::new(), Vec::new());
    let (mut ok_type, mut ok_press) = (0, 0);
    for i in 0..n {
        let id = format!("INV-{}", 2041 + i);
        let t = Instant::now();
        if type_verified(&app, &id).expect("set_value") {
            ok_type += 1;
        }
        t_type.push(ms(t.elapsed()));
        let t = Instant::now();
        if press_verified(&app, &format!("Approved {id}")).expect("press") {
            ok_press += 1;
        }
        t_press.push(ms(t.elapsed()));
        // Reset the status so the next press cannot be satisfied by a stale value.
        let _ = patterns::set_value(&find(&app, "Invoice", "edit"), "");
        let _ = patterns::invoke(&find(&app, "Approve", "button"));
    }
    let (fg1, cur1) = (foreground_window(), cursor_pos());
    println!(
        "LIVE type  verified {ok_type}/{n}  median {:.1} ms  p95 {:.1} ms",
        pct(&mut t_type.clone(), 0.5),
        pct(&mut t_type, 0.95)
    );
    println!(
        "LIVE press verified {ok_press}/{n}  median {:.1} ms  p95 {:.1} ms",
        pct(&mut t_press.clone(), 0.5),
        pct(&mut t_press, 0.95)
    );
    println!("LIVE foreground unchanged: {}  cursor unchanged: {}", fg0 == fg1, cur0 == cur1);
    assert_eq!(ok_type, n);
    assert_eq!(ok_press, n);
    assert_eq!(cur0, cur1, "an AX action must not move the user's real pointer");

    // Negative controls: the verifier must not rubber-stamp a failure. Approving
    // an empty invoice makes the app show an error, so "Approved" must come back false.
    patterns::set_value(&find(&app, "Invoice", "edit"), "").unwrap();
    let claimed = press_verified(&app, "Approved").unwrap();
    println!(
        "LIVE negative (press with empty invoice) verified={claimed}  status now: {:?}",
        reread(&app, "Approval status", "text")
    );
    assert!(!claimed, "verifier claimed success for an action that failed");
    // Writing to a read-only field must be an error, never Ok.
    let r = patterns::set_value(&find(&app, "Approval status", "text"), "Approved");
    println!("LIVE negative (set_value on a read-only label): {:?}", r.as_ref().map_err(|e| e.to_string()));
    assert!(r.is_err());
    assert_ne!(reread(&app, "Approval status", "text"), "Approved");
}

#[test]
#[ignore = "live: needs the Accessibility and Screen Recording permissions"]
fn captures_the_screen() {
    assert!(
        ghost_macos::capture::display::screen_capture_trusted(),
        "Screen Recording is not granted to the launching app, so macOS would return wallpaper only"
    );
    let t = Instant::now();
    let png = ghost_macos::capture::capture_screen().expect("capture_screen");
    println!("LIVE screenshot: {} bytes PNG in {:.0} ms", png.len(), ms(t.elapsed()));
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
}

/// Act on a window that is not frontmost and check that the user's foreground
/// window and real pointer did not move.
#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn acts_on_a_background_window_without_moving_the_foreground() {
    let a = launch(); // activates itself
    let b = launch(); // activates itself too, so `b` is now frontmost and `a` is behind it
    std::thread::sleep(Duration::from_millis(500));
    let fg_pid = |h: isize| ghost_macos::system::window_pid(h);
    let (fg0, cur0) = (foreground_window(), cursor_pos());
    assert_eq!(fg_pid(fg0), b.child.id(), "setup: the second app should be frontmost");
    let ok_type = type_verified(&a, "INV-BG-1").expect("set_value on a background window");
    let ok_press = press_verified(&a, "Approved INV-BG-1").expect("press on a background window");
    let (fg1, cur1) = (foreground_window(), cursor_pos());
    println!("LIVE background: type verified={ok_type} press verified={ok_press}");
    println!(
        "LIVE background: foreground pid before={} after={} (unchanged: {})  cursor unchanged: {}",
        fg_pid(fg0),
        fg_pid(fg1),
        fg_pid(fg0) == fg_pid(fg1),
        cur0 == cur1
    );
    assert!(ok_type && ok_press);
    assert_eq!(fg_pid(fg0), fg_pid(fg1), "acting stole the foreground");
    assert_eq!(cur0, cur1);
}

/// `find_by_name_fast` must look in the foreground window first and not touch
/// other apps when the target is there. A background copy of the app is frozen
/// with SIGSTOP: a full walk would wait out the 1.5 s AX messaging timeout on
/// it, the foreground-first lookup never talks to it.
#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn fast_lookup_does_not_walk_other_apps() {
    let a = launch();
    let b = launch(); // activates itself, so `b` is frontmost
    std::thread::sleep(Duration::from_millis(500));
    let fg_pid = ghost_macos::system::window_pid(foreground_window());
    assert_eq!(fg_pid, b.child.id(), "setup: the second app should be frontmost");
    let stop = |sig: &str| {
        let status = Command::new("kill").args([sig, &a.child.id().to_string()]).status().unwrap();
        assert!(status.success());
    };
    stop("-STOP");
    let t = Instant::now();
    let hit = UiaTree::new().unwrap().find_by_name_fast("Approve");
    let took = t.elapsed();
    stop("-CONT");
    let hit = hit.unwrap().expect("no Approve button found");
    println!("LIVE fast lookup with a frozen background app: {:.0} ms", ms(took));
    assert_eq!(hit.native_window_handle(), b.hwnd, "found the button in the wrong window");
    assert!(took < Duration::from_millis(1000), "fast lookup waited on the frozen app: {took:?}");
}

/// Regression for the act-on-the-wrong-app hazard: with another app in front,
/// a lookup that names no window must not find (and so must never press) the
/// background app's "Approve" button. Naming the window still reaches it.
#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn an_unscoped_lookup_never_presses_a_background_apps_button() {
    let app = launch();
    // Finder is always running and has no "Approve" button: bring it to the front.
    let st = Command::new("/usr/bin/open").args(["-a", "Finder"]).status().expect("open -a Finder");
    assert!(st.success());
    let t0 = Instant::now();
    while ghost_macos::system::window_pid(foreground_window()) == app.child.id() {
        assert!(t0.elapsed() < Duration::from_secs(5), "setup: Finder never came to the front");
        std::thread::sleep(Duration::from_millis(100));
    }
    let status_before = reread(&app, "Approval status", "text");
    let tree = UiaTree::new().unwrap();
    for name in ["Approve", "Approv", "Invoice"] {
        let hit = tree.find_by_name_fast(name).expect("lookup");
        let pid = hit.as_ref().map(|e| ghost_macos::system::window_pid(e.native_window_handle()));
        println!("LIVE unscoped {name:?} with Finder in front: hit in pid {pid:?}");
        assert!(
            pid != Some(app.child.id()),
            "an unscoped lookup for {name:?} returned the background app's element"
        );
    }
    assert!(tree.find_by_role_fast("edit").unwrap().is_none_or(|e| e.native_window_handle() != app.hwnd));
    assert_eq!(reread(&app, "Approval status", "text"), status_before, "the background app was acted on");
    // Naming the window is how a caller reaches it on purpose.
    assert!(tree.find_by_name_in_hwnd(app.hwnd, "Approve").unwrap().is_some());
}

/// InvoiceApp has no main menu, so Cmd+A (Edit > Select All) does nothing and
/// a Delete after it only backspaces one character. `clear_focused_field` must
/// empty the focused field anyway.
#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn clear_focused_field_empties_a_menu_less_text_field() {
    let app = launch();
    assert!(
        ghost_macos::uia::tree::ensure_foreground(app.hwnd, 2000).unwrap(),
        "setup: InvoiceApp never became the focused window"
    );
    patterns::set_value(&find(&app, "Invoice", "edit"), "INV-STALE").unwrap();
    assert_eq!(reread(&app, "Invoice", "edit"), "INV-STALE");
    find(&app, "Invoice", "edit").set_focus().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    ghost_macos::input::keyboard::clear_focused_field().expect("clear_focused_field");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        reread(&app, "Invoice", "edit"),
        "",
        "clear_focused_field left text in a field whose app has no Edit > Select All menu"
    );
}

/// A secure field must not be cleared by writing `AXValue` (that attribute is
/// the password). The clear still has to empty it: via the selection range
/// when AX exposes one, otherwise via the text-system key bindings.
#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn clear_focused_field_empties_a_secure_field() {
    let app = launch();
    assert!(ghost_macos::uia::tree::ensure_foreground(app.hwnd, 2000).unwrap());
    let field = find(&app, "Password", "edit");
    field.set_focus().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    ghost_macos::input::keyboard::type_text("secret").expect("type into the secure field");
    std::thread::sleep(Duration::from_millis(150));
    let mid = secure_len(&find(&app, "Password", "edit"));
    println!("LIVE secure field length after typing: {mid:?}");
    assert_eq!(mid, Some(6), "could not see that the secure field received 'secret'");
    find(&app, "Password", "edit").set_focus().unwrap();
    ghost_macos::input::keyboard::clear_focused_field().expect("clear the secure field");
    std::thread::sleep(Duration::from_millis(150));
    let after = secure_len(&find(&app, "Password", "edit"));
    println!("LIVE secure field length after clear: {after:?}");
    assert_eq!(after, Some(0), "secure field was not cleared");
}

/// Length of a secure field without reading its text. Same rule as
/// [`ghost_macos::uia::element::ax_reported_len`]: a count wins, and an empty
/// `AXValue` is zero because a holding `NSSecureTextField` reads as bullets.
fn secure_len(el: &UiaElement) -> Option<i64> {
    let ax = el.ax()?;
    let count = ax.string_attr("AXNumberOfCharacters").and_then(|s| s.parse().ok());
    ghost_macos::uia::element::ax_reported_len(count, ax.string_attr("AXValue").as_deref())
}
