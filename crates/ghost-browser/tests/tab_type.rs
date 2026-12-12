//! `Tab::type_text` with `clear` against a real headless browser, on every platform.
//!
//! Before this test `clear` only reset elements that have a `value`, so typing
//! into a contenteditable element that already held text returned Ok and left
//! the new text next to the old ("newOLD").
//!
//! Needs a Chromium-family browser that `find_browser` can see (see
//! `tab_wait.rs`). With none it prints why and passes, unless
//! `GHOST_REQUIRE_BROWSER=1` turns a missing browser into a failure.

use ghost_browser::launch::find_browser;
use ghost_browser::{Browser, BrowserError, LaunchMode, LaunchOptions};
use std::path::PathBuf;

fn browser() -> Option<PathBuf> {
    let found = find_browser().ok();
    if found.is_none() {
        assert!(
            std::env::var("GHOST_REQUIRE_BROWSER").as_deref() != Ok("1"),
            "GHOST_REQUIRE_BROWSER=1 but no Chromium-family browser was found"
        );
        eprintln!("skipped: no Chromium-family browser (set GHOST_BROWSER_PATH)");
    }
    found
}

// A text input, a textarea and a contenteditable div, each already holding "OLD".
const PAGE: &str = "data:text/html,<title>fields</title><body>\
<input id=i value=OLD><textarea id=t>OLD</textarea><div id=c contenteditable=true>OLD</div></body>";

#[tokio::test]
async fn type_text_with_clear_replaces_what_a_field_holds() {
    let Some(exe) = browser() else { return };
    let profile = std::env::temp_dir().join(format!("ghost-tab-type-{}", std::process::id()));
    let opts = LaunchOptions {
        mode: LaunchMode::Headless,
        user_data_dir: profile.clone(),
        executable: Some(exe),
        ..LaunchOptions::default()
    };
    let browser = Browser::launch(&opts).await.expect("launch headless browser");

    let outcome = async {
        let tab = browser.new_tab(PAGE).await?;
        tab.wait_for_load(10_000).await?;
        let mut held = Vec::new();
        for (sel, read) in [("#i", "i.value"), ("#t", "t.value"), ("#c", "c.textContent")] {
            tab.type_text(sel, "new", true).await?;
            let js = format!("(() => {{ const i = document.getElementById('i'), t = document.getElementById('t'), c = document.getElementById('c'); return {read}; }})()");
            held.push(tab.eval(&js).await?);
        }
        Ok::<_, BrowserError>(held)
    }
    .await;

    let _ = browser.close().await;
    // The browser holds its profile files for a moment after Browser.close.
    for _ in 0..20 {
        if std::fs::remove_dir_all(&profile).is_ok() || !profile.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let held = outcome.expect("type into each field");
    let strings: Vec<_> = held.iter().map(|v| v.as_str().unwrap_or("?").to_string()).collect();
    assert_eq!(strings, ["new", "new", "new"], "input, textarea and contenteditable each hold only the new text");
}
