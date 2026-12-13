//! The two checks PR #56 left to be done by hand, as live tests on macOS:
//! multi-line text into a chat-style field must not press Enter, and a type
//! whose target ignores the write must leave the app in front untouched.
//!
//! These are `#[ignore]`d so a normal `cargo test` stays fast and desktop-free.
//! Run them on a Mac, in a desktop session:
//! `cargo test -p ghost-session --test live_unattended_checks -- --ignored --nocapture --test-threads=1`
//!
//! Both drive only what they launch: a throwaway Chrome (`web_fields`) and
//! SecureApp (`secure_app`), each checked by pid before anything is posted.

#![cfg(target_os = "macos")]

#[path = "../../ghost-macos/tests/secure_app/mod.rs"]
mod secure_app;
mod web_fields;

use ghost_session::{By, GhostSession};
use serde_json::Value;
use web_fields::{n_iter, sleep, Web};

const MULTILINE: &str = "line one\nline two";

/// Typing a line break by keys would send Return, which submits most chat
/// boxes. The page counts every plain Enter it receives.
#[test]
#[ignore = "live: needs Chrome, the Accessibility and Screen Recording permissions and a desktop session"]
fn multi_line_text_never_presses_enter_in_a_web_field() {
    let (n, w) = (n_iter(), Web::launch());
    let session = GhostSession::new().unwrap();
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    sleep(300);
    for (id, name) in [("ce", "EditableDiv"), ("ta", "TextAreaField")] {
        let (mut enters, mut both_lines, mut verified_true) = (0, 0, 0);
        let mut last = Value::Null;
        for _ in 0..n {
            w.reset();
            sleep(40);
            w.raise();
            w.guard("multi-line act");
            let r = w.rt.block_on(session.act(By::Name(name.into()), "type", Some(MULTILINE))).expect("act type");
            sleep(300);
            enters += w.ev(&format!("window.enters[{id:?}] || 0")).as_u64().unwrap_or(0);
            let dom = w.snap(id)["dom"].as_str().unwrap_or("").to_string();
            both_lines += (dom.contains("line one") && dom.contains("line two")) as usize;
            verified_true += (r["verified"] == Value::Bool(true)) as usize;
            last = r["verified"].clone();
        }
        println!("LIVE multi-line {id}: Enter key presses {enters}, both lines in the DOM {both_lines}/{n}, verified:true {verified_true}/{n}, last verified={last}");
        assert_eq!(enters, 0, "{id}: a line break was sent as Enter");
    }
}

/// A type into SecureApp's Swallow field (it accepts AX writes and keeps
/// nothing) while our Chrome is in front holding text: the read-back fails and
/// the clear-and-paste fallback must not run against Chrome.
#[test]
#[ignore = "live: needs Chrome, the Accessibility and Screen Recording permissions and a desktop session"]
fn a_swallowed_type_leaves_the_app_in_front_untouched() {
    let n = n_iter();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let session = GhostSession::new().unwrap();
    let app = secure_app::launch(true, false);
    let w = Web::launch();
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    let (mut fg_kept, mut bg_kept, mut fg_true, mut bg_true) = (0, 0, 0, 0);
    for i in 0..2 * n {
        let background = i % 2 == 1;
        w.reset();
        w.ev("(() => { const e = document.getElementById('t'); e.value = 'KEEP'; e.focus(); })()");
        w.raise();
        w.guard("swallow act with Chrome in front");
        let r = if background {
            rt.block_on(session.act_background("Secure Test", By::Name("Swallow".into()), "type", Some("Dummy-Pass-123!"), None, Some(app.hwnd), Some("edit")))
        } else {
            rt.block_on(session.act(By::Name("Swallow".into()), "type", Some("Dummy-Pass-123!")))
        };
        sleep(400);
        let s = w.snap("t");
        let kept = s["dom"].as_str() == Some("KEEP") && s["n"].as_u64() == Some(0);
        let claimed = matches!(&r, Ok(v) if v["verified"] == Value::Bool(true));
        if background {
            bg_kept += kept as usize;
            bg_true += claimed as usize;
        } else {
            fg_kept += kept as usize;
            fg_true += claimed as usize;
        }
        assert!(kept, "Chrome's field changed ({}): {s} after {r:?}", if background { "background" } else { "foreground" });
    }
    println!("LIVE swallow with Chrome in front: foreground act left Chrome untouched {fg_kept}/{n} (verified:true {fg_true}), background act {bg_kept}/{n} (verified:true {bg_true})");
    assert_eq!((fg_true, bg_true), (0, 0), "a swallowed write was reported verified");
    drop(app);
}

/// Control for the Enter count above: a line break typed as raw keys is seen.
#[test]
#[ignore = "live: needs Chrome, the Accessibility permission and a desktop session"]
fn the_page_counts_an_enter_typed_as_keys() {
    let w = Web::launch();
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    sleep(300);
    w.reset();
    w.raise();
    // Focus through accessibility, as ghost does: a script focus() leaves the
    // key focus in Chrome's address bar.
    w.find("EditableDiv").expect("EditableDiv").set_focus().expect("AXFocused");
    sleep(200);
    assert_eq!(w.ev("document.activeElement.id").as_str(), Some("ce"), "the field must hold the key focus");
    w.guard("raw key control");
    ghost_macos::input::keyboard::type_text("a\nb").expect("type_text");
    sleep(300);
    let enters = w.ev("window.enters['ce'] || 0").as_u64().unwrap_or(0);
    println!("LIVE control: raw keys \"a\\nb\" -> Enter presses seen {enters}");
    assert!(enters >= 1, "the page's Enter counter did not see a real Return");
}
