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

use std::time::{Duration, Instant};
use web_fields::{sleep, Web, FIELDS};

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
