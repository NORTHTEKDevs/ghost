//! Live macOS Accessibility tests against `testapp/SecureApp.swift`: a secure
//! (password) text field, a plain one and one whose AX writes are ignored.
//!
//! These are `#[ignore]`d so a normal `cargo test` stays fast and desktop-free.
//! Run them on a Mac, in a desktop session:
//! `cargo test -p ghost-macos --test live_fields -- --ignored --nocapture --test-threads=1`
//!
//! The permissions are the ones `live_ax` needs. Set `GHOST_SECURE_APP` to a
//! prebuilt SecureApp and `GHOST_LIVE_N` to change the iteration count.

#![cfg(target_os = "macos")]

mod secure_app;

use ghost_macos::input;
use ghost_macos::uia::patterns;
use secure_app::{launch, n_iter, sleep, SAMPLES};

/// AX hides a secure field's value as one bullet per UTF-16 unit.
fn bullets(s: &str) -> usize {
    s.encode_utf16().count()
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn reports_a_secure_text_field_as_secure() {
    let mut app = launch(true, true);
    app.guard("probe");
    let secret = app.field("Secret");
    let plain = app.field("Plain");
    let swallow = app.field("Swallow");
    println!(
        "LIVE secure subrole={:?} ghost role={} is_secure={}",
        secret.ax().unwrap().string_attr("AXSubrole"),
        secret.role_name(),
        secret.is_secure()
    );
    assert!(secret.is_secure(), "AXSecureTextField must read as secure");
    assert!(!plain.is_secure() && !swallow.is_secure(), "a plain field must not read as secure");
    // Secure keeps the role every text field has, so role="edit" lookups still find it.
    assert_eq!(secret.role_name(), "edit");
    assert_eq!(plain.role_name(), "edit");
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn sets_a_secure_field_whose_value_reads_back_as_bullets() {
    let n = n_iter();
    let mut app = launch(true, true);
    for text in SAMPLES {
        let (mut landed, mut bulleted) = (0, 0);
        for _ in 0..n {
            app.guard("ax set");
            let el = app.field("Secret");
            patterns::set_value(&el, text).expect("set_value");
            let truth = app.wait_truth("secret", |v| v == text, 300);
            let reread = app.field("Secret").value_text().unwrap_or_default();
            landed += (truth == text) as usize;
            bulleted += (reread.chars().count() == bullets(text) && reread != text) as usize;
            patterns::set_value(&el, "").ok();
            sleep(30);
        }
        println!("LIVE secure set {text:?}: landed {landed}/{n}, AXValue = {} bullets {bulleted}/{n}", bullets(text));
        assert_eq!(landed, n);
        assert_eq!(bulleted, n, "the AXValue of a secure field must never be the real text");
    }
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn types_into_a_secure_field_with_secure_event_input_on() {
    let n = n_iter();
    let mut app = launch(true, true);
    for text in SAMPLES {
        let mut landed = 0;
        for _ in 0..n {
            app.reset("Secret");
            assert!(app.sei(), "Secure Event Input must be on while the secure field is focused");
            app.guard("type");
            input::type_text(text).expect("type_text");
            landed += (app.wait_truth("secret", |v| v == text, 600) == text) as usize;
        }
        println!("LIVE secure type {text:?}: landed {landed}/{n}");
        assert_eq!(landed, n);
    }
}
