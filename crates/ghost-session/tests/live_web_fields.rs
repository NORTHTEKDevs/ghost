//! Live checks of text fields in a web page, on macOS: a throwaway Chrome that
//! Ghost launches itself (temp profile, windowed) showing `fixtures/fields.html`.
//!
//! These are `#[ignore]`d so a normal `cargo test` stays fast and desktop-free.
//! Run them on a Mac, in a desktop session:
//! `cargo test -p ghost-session --test live_web_fields -- --ignored --nocapture --test-threads=1`
//!
//! The permissions are the ones `ghost-macos`'s `live_ax` needs, and Chrome must
//! be installed. Ground truth is the page's own JavaScript (see
//! `web_fields/mod.rs`). Set `GHOST_LIVE_N` to change the iteration count.

#![cfg(target_os = "macos")]

mod web_fields;

use serde_json::Value;
use std::time::{Duration, Instant};
use web_fields::{n_iter, sleep, Web, FIELDS};

#[test]
#[ignore = "live: needs Chrome, the Accessibility permission and a desktop session"]
fn finds_the_fields_of_a_chrome_page_without_a_manual_accessibility_switch() {
    let runs = 3;
    let mut found = 0;
    for run in 0..runs {
        let w = Web::launch();
        let t0 = Instant::now();
        let first = FIELDS.iter().filter(|(_, name)| w.find(name).is_some()).count();
        let first_ms = t0.elapsed().as_millis();
        let mut at: Vec<Option<u128>> = FIELDS.iter().map(|(_, name)| (first > 0 && w.find(name).is_some()).then_some(first_ms)).collect();
        while t0.elapsed() < Duration::from_secs(8) && at.iter().any(Option::is_none) {
            for (slot, (_, name)) in at.iter_mut().zip(FIELDS) {
                if slot.is_none() && w.find(name).is_some() {
                    *slot = Some(t0.elapsed().as_millis());
                }
            }
            sleep(50);
        }
        found += at.iter().flatten().count();
        println!("LIVE chrome run {run}: first lookup of 6 fields took {first_ms} ms and found {first}; found at (ms) {at:?}");
    }
    println!("LIVE chrome fields discovered: {found}/{}", runs * FIELDS.len());
    assert_eq!(found, runs * FIELDS.len());
}

const SAMPLES: [&str; 2] = ["Dummy-Text-123!", "pässwörd 日本語 😀 👨\u{200d}👩\u{200d}👧"];

/// `GhostSession::act(type)` into every kind of web field: what the page's own
/// script received against what ghost reported. The invariant is that
/// `verified:true` is never claimed for text the page did not receive.
#[test]
#[ignore = "live: needs Chrome, the Accessibility and Screen Recording permissions and a desktop session"]
fn foreground_type_reaches_the_page_in_every_kind_of_field() {
    let (n, w) = (n_iter(), Web::launch());
    let session = ghost_session::GhostSession::new().unwrap();
    // The first lookup turns the page's accessibility tree on.
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    sleep(300);
    for (id, name) in FIELDS {
        for text in SAMPLES {
            let (mut dom_ok, mut page_ok, mut verified, mut false_verified) = (0, 0, 0, 0);
            for _ in 0..n {
                w.reset();
                sleep(40);
                w.raise();
                w.guard("session act");
                let r = w.rt.block_on(session.act(ghost_session::By::Name(name.into()), "type", Some(text))).expect("act type");
                sleep(300);
                let dom = w.snap(id)["dom"].as_str() == Some(text);
                let page = w.page_saw(id, text);
                let claimed = r["verified"] == Value::Bool(true);
                dom_ok += dom as usize;
                page_ok += page as usize;
                verified += claimed as usize;
                false_verified += (claimed && !page) as usize;
            }
            println!("LIVE act {id} {text:?}: DOM {dom_ok}/{n}, page's script saw it {page_ok}/{n}, verified:true {verified}/{n}, verified:true but page did not see it {false_verified}/{n}");
            assert_eq!(false_verified, 0, "{id}: verified:true for text the page never received");
            assert_eq!((dom_ok, page_ok), (n, n), "{id}");
        }
    }
}

/// The background path sets the value through accessibility and sends no key
/// events, so a contenteditable element never tells its page. It must not say
/// verified:true.
#[test]
#[ignore = "live: needs Chrome and the Accessibility permission and a desktop session"]
fn background_type_into_a_web_text_area_is_not_reported_verified() {
    let (n, w) = (n_iter(), Web::launch());
    let session = ghost_session::GhostSession::new().unwrap();
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    sleep(300);
    for (id, name) in [("ta", "TextAreaField"), ("ce", "EditableDiv")] {
        let (mut dom_ok, mut page_ok, mut verified_true) = (0, 0, 0);
        for _ in 0..n {
            w.reset();
            sleep(40);
            let text = SAMPLES[0];
            let hwnd = Some(w.hwnd);
            let r = w
                .rt
                .block_on(session.act_background("Ghost Fields", ghost_session::By::Name(name.into()), "type", Some(text), None, hwnd, Some("edit")))
                .expect("act_background type");
            sleep(300);
            dom_ok += (w.snap(id)["dom"].as_str() == Some(text)) as usize;
            page_ok += w.page_saw(id, text) as usize;
            verified_true += (r["verified"] == Value::Bool(true)) as usize;
        }
        println!("LIVE background {id}: DOM {dom_ok}/{n}, page's script saw it {page_ok}/{n}, verified:true {verified_true}/{n}");
        assert_eq!(dom_ok, n, "{id}");
        // Both are AXTextArea to Chrome, so neither may claim a verified page.
        assert_eq!(verified_true, 0, "{id}: verified:true although the page may not have been told");
    }
}

/// `clear_focused_field` posts Cmd+A and Delete. In Chrome, Select All is a
/// menu command routed through the browser process, so a Delete posted right
/// behind it can reach the page first and leave all but the last character.
/// `GHOST_LIVE_CLEAR_N` is the runs per field (default 40).
#[test]
#[ignore = "live: needs Chrome and the Accessibility permission and a desktop session"]
fn clear_focused_field_empties_a_chrome_field_every_time() {
    let n: usize = std::env::var("GHOST_LIVE_CLEAR_N").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    let w = Web::launch();
    assert!(w.find("TextInput").is_some(), "the page's fields must be discoverable");
    sleep(300);
    let text = SAMPLES[0];
    let (mut cleared, mut total) = (0, 0);
    for (id, name) in [("t", "TextInput"), ("ce", "EditableDiv"), ("fi", "FrameInput")] {
        let (mut ok, mut left) = (0, std::collections::BTreeMap::<String, usize>::new());
        for _ in 0..n {
            w.reset();
            sleep(40);
            w.raise();
            w.find(name).expect("the field").set_focus().ok();
            let t0 = Instant::now();
            while w.snap(id)["active"] != Value::Bool(true) && t0.elapsed() < Duration::from_millis(800) {
                sleep(15);
            }
            w.guard("type");
            ghost_macos::input::type_text(text).expect("type_text");
            while w.snap(id)["dom"].as_str() != Some(text) && t0.elapsed() < Duration::from_millis(2500) {
                sleep(15);
            }
            w.guard("clear");
            ghost_macos::input::keyboard::clear_focused_field().expect("clear_focused_field");
            sleep(250);
            let dom = w.snap(id)["dom"].as_str().unwrap_or("?").to_string();
            if dom.is_empty() {
                ok += 1;
            } else {
                *left.entry(dom).or_default() += 1;
            }
            ghost_macos::input::keyboard::release_held_modifiers();
        }
        println!("LIVE clear {id}: emptied {ok}/{n}, left behind {left:?}");
        cleared += ok;
        total += n;
    }
    println!("LIVE clear_focused_field in Chrome: {cleared}/{total}");
    assert_eq!(cleared, total);
}
