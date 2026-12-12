//! Live check of `GhostSession::act(type)`'s verdict against what the app
//! really holds, on macOS, with `ghost-macos/testapp/SecureApp.swift`: a plain
//! field, a secure (password) field, and a "Swallow" field whose AX writes
//! return success but change nothing.
//!
//! These are `#[ignore]`d so a normal `cargo test` stays fast and desktop-free.
//! Run them on a Mac, in a desktop session:
//! `cargo test -p ghost-session --test live_type_verify -- --ignored --nocapture --test-threads=1`
//!
//! The permissions are the ones `ghost-macos`'s `live_ax` needs. Set
//! `GHOST_SECURE_APP` to a prebuilt SecureApp and `GHOST_LIVE_N` to change the
//! iteration count.

#![cfg(target_os = "macos")]

#[path = "../../ghost-macos/tests/secure_app/mod.rs"]
mod secure_app;

use ghost_session::{By, GhostSession};
use secure_app::{launch, n_iter, App, SAMPLES};
use serde_json::Value;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// One foreground `type` into `label`: the result JSON and what the app holds afterwards.
fn act_type(rt: &tokio::runtime::Runtime, session: &GhostSession, app: &mut App, label: &str, text: &str) -> (Value, String) {
    app.reset(label);
    app.guard("session type");
    let r = rt.block_on(session.act(By::Name(label.into()), "type", Some(text))).expect("act type");
    (r, app.wait_truth(&label.to_lowercase(), |v| v == text, 300))
}

#[test]
#[ignore = "live: needs the Accessibility and Screen Recording permissions and a desktop session"]
fn foreground_type_into_a_field_that_swallows_the_write_is_not_verified() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, false);
    for text in SAMPLES {
        let (mut landed, mut verified_true, mut verified_false) = (0, 0, 0);
        for _ in 0..n {
            let (r, truth) = act_type(&rt, &session, &mut app, "Swallow", text);
            landed += (truth == text) as usize;
            verified_true += (r["verified"] == Value::Bool(true)) as usize;
            verified_false += (r["verified"] == Value::Bool(false)) as usize;
            // The claim must match the app: verified:true only if the text is really there.
            assert!(r["verified"] != Value::Bool(true) || truth == text, "false verified:true, app holds {truth:?}: {r}");
            assert_eq!(r["verified_by"], "read_back", "{r}");
        }
        println!("LIVE swallow {text:?}: landed {landed}/{n}, verified:true {verified_true}/{n}, verified:false {verified_false}/{n}");
        // The field ignores AX writes and this app has no Edit > Paste, so nothing lands.
        assert_eq!((landed, verified_false), (0, n));
    }
}

#[test]
#[ignore = "live: needs the Accessibility and Screen Recording permissions and a desktop session"]
fn foreground_type_into_a_plain_field_is_verified_by_read_back() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, false);
    for text in SAMPLES {
        let (mut landed, mut verified) = (0, 0);
        for _ in 0..n {
            let (r, truth) = act_type(&rt, &session, &mut app, "Plain", text);
            landed += (truth == text) as usize;
            verified += (r["verified"] == Value::Bool(true) && r["verified_by"] == "read_back") as usize;
            if truth != text || r["verified"] != Value::Bool(true) {
                println!("LIVE plain unexpected: app holds {truth:?}: {r}");
            }
        }
        println!("LIVE plain {text:?}: landed {landed}/{n}, verified:true by read_back {verified}/{n}");
        assert_eq!((landed, verified), (n, n));
    }
}

#[test]
#[ignore = "live: needs the Accessibility and Screen Recording permissions and a desktop session"]
fn foreground_type_into_a_secure_field_reports_the_character_count() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, true);
    for text in SAMPLES {
        let (mut landed, mut counted) = (0, 0);
        for _ in 0..n {
            let (r, truth) = act_type(&rt, &session, &mut app, "Secret", text);
            landed += (truth == text) as usize;
            let note = r["note"].as_str().unwrap_or_default();
            let want = format!("{} characters are present, matching the {} typed", text.encode_utf16().count(), text.encode_utf16().count());
            counted += (note.contains(&want)) as usize;
            // Not a read-back, so never true; the OS hides the value, so not a failure either.
            assert_eq!(r["verified"], Value::Null, "{r}");
            assert_eq!(r["secure"], true, "{r}");
        }
        println!("LIVE secure {text:?}: landed {landed}/{n}, note reports the count {counted}/{n}");
        assert_eq!((landed, counted), (n, n));
    }
}

/// One background `type` into `label`: the result (or the error text) and what the app holds afterwards.
fn act_background_type(rt: &tokio::runtime::Runtime, session: &GhostSession, app: &mut App, label: &str, text: &str) -> (Result<Value, String>, String) {
    app.reset(label);
    app.guard("session background type");
    let hwnd = Some(app.hwnd);
    let r = rt.block_on(session.act_background("Secure Test", By::Name(label.into()), "type", Some(text), None, hwnd, Some("edit")));
    (r.map_err(|e| e.to_string()), app.wait_truth(&label.to_lowercase(), |v| v == text, 300))
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn background_type_sets_the_ax_value_and_reads_it_back() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, false);
    for text in SAMPLES {
        let (mut landed, mut verified, mut errors) = (0, 0, 0);
        for _ in 0..n {
            let (r, truth) = act_background_type(&rt, &session, &mut app, "Plain", text);
            landed += (truth == text) as usize;
            match r {
                Ok(v) => verified += (v["verified"] == Value::Bool(true) && v["via"] == "value_pattern") as usize,
                Err(e) => {
                    errors += 1;
                    println!("LIVE background plain error: {e}");
                }
            }
        }
        println!("LIVE background plain {text:?}: landed {landed}/{n}, verified:true via value_pattern {verified}/{n}, errors {errors}/{n}");
        assert_eq!((landed, verified, errors), (n, n, 0));
    }
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn background_type_into_a_field_that_swallows_the_write_is_not_verified() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, false);
    for text in SAMPLES {
        let (mut landed, mut verified_false) = (0, 0);
        for _ in 0..n {
            let (r, truth) = act_background_type(&rt, &session, &mut app, "Swallow", text);
            landed += (truth == text) as usize;
            let v = r.expect("a field that ignores the write is reported, not an error");
            verified_false += (v["verified"] == Value::Bool(false)) as usize;
        }
        println!("LIVE background swallow {text:?}: landed {landed}/{n}, verified:false {verified_false}/{n}");
        assert_eq!((landed, verified_false), (0, n));
    }
}

#[test]
#[ignore = "live: needs the Accessibility permission and a desktop session"]
fn background_type_into_a_secure_field_reports_the_character_count() {
    let (rt, session, n) = (runtime(), GhostSession::new().unwrap(), n_iter());
    let mut app = launch(true, true);
    for text in SAMPLES {
        let (mut landed, mut counted) = (0, 0);
        for _ in 0..n {
            let (r, truth) = act_background_type(&rt, &session, &mut app, "Secret", text);
            landed += (truth == text) as usize;
            let v = r.expect("background type into a secure field");
            let count = text.encode_utf16().count();
            counted += v["note"].as_str().unwrap_or_default().contains(&format!("{count} characters are present, matching the {count} typed")) as usize;
            assert_eq!((v["verified"].clone(), v["secure"].clone()), (Value::Null, Value::Bool(true)), "{v}");
        }
        println!("LIVE background secure {text:?}: landed {landed}/{n}, note reports the count {counted}/{n}");
        assert_eq!((landed, counted), (n, n));
    }
}
