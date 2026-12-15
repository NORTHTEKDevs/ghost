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

/// One `type_text(selector, text, clear = true)`: the script run before it and
/// the expression read after it.
struct Step {
    before: &'static str,
    selector: &'static str,
    text: &'static str,
    read: &'static str,
}

/// One headless browser at a time. Three starting at once on a loaded Windows
/// CI runner missed the launch's single 5 s `/json/version` request (2 of 3 runs
/// on 2026-12-15), so the tests in this file take turns.
static ONE_BROWSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What each step read back, or `None` with no browser. `tag` keeps the
/// profiles of tests apart.
async fn read_after_typing(tag: &str, page: &str, steps: &[Step]) -> Option<Vec<String>> {
    let exe = browser()?;
    let _turn = ONE_BROWSER.lock().await;
    let profile = std::env::temp_dir().join(format!("ghost-tab-type-{tag}-{}", std::process::id()));
    let opts = LaunchOptions {
        mode: LaunchMode::Headless,
        user_data_dir: profile.clone(),
        executable: Some(exe),
        ..LaunchOptions::default()
    };
    let browser = Browser::launch(&opts).await.expect("launch headless browser");

    let outcome = async {
        let tab = browser.new_tab(page).await?;
        tab.wait_for_load(10_000).await?;
        let mut held = Vec::new();
        for s in steps {
            tab.eval(s.before).await?;
            tab.type_text(s.selector, s.text, true).await?;
            held.push(tab.eval(s.read).await?.as_str().unwrap_or("?").to_string());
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
    Some(outcome.expect("type into each field"))
}

fn every_field(text: &'static str) -> [Step; 3] {
    [
        ("#i", "document.getElementById('i').value"),
        ("#t", "document.getElementById('t').value"),
        ("#c", "document.getElementById('c').textContent"),
    ]
    .map(|(selector, read)| Step { before: "0", selector, text, read })
}

#[tokio::test]
async fn type_text_with_clear_replaces_what_a_field_holds() {
    let Some(held) = read_after_typing("replace", PAGE, &every_field("new")).await else { return };
    assert_eq!(held, ["new", "new", "new"], "input, textarea and contenteditable each hold only the new text");
}

/// With nothing to type, `clear` still leaves every kind of field empty.
#[tokio::test]
async fn type_text_with_clear_and_no_text_empties_a_field() {
    let Some(held) = read_after_typing("empty", PAGE, &every_field("")).await else { return };
    assert_eq!(held, ["", "", ""], "input, textarea and contenteditable");
}

/// A selector can name one block inside a rich editor. Only that block may be
/// replaced: the editor's other blocks are the user's document.
#[tokio::test]
async fn type_text_with_clear_leaves_the_rest_of_an_editor_alone() {
    const EDITOR: &str = "data:text/html,<body><div id=h contenteditable=true><p id=a>KEEP</p><p id=b>OLD</p></div></body>";
    const READ: &str = "[...document.querySelectorAll('#h p')].map(p => p.textContent).join('|')";
    let step = |before| Step { before, selector: "#b", text: "new", read: READ };
    let editor_focused = [step("document.getElementById('h').focus()")];
    let Some(held) = read_after_typing("block", EDITOR, &editor_focused).await else { return };
    assert_eq!(held, ["KEEP|new"], "the editor had the focus");
    let Some(held) = read_after_typing("block-unfocused", EDITOR, &[step("0")]).await else { return };
    assert_eq!(held, ["KEEP|new"], "nothing had the focus");
}
