//! Two isolated handles on one real headless browser, standing in for two
//! agents that share the user's logged-in browser.
//!
//! Same browser rules as `tab_wait.rs`: with no Chromium-family browser it
//! prints why and passes, unless `GHOST_REQUIRE_BROWSER=1`.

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

fn ids(tabs: &[ghost_browser::TabInfo]) -> Vec<&str> {
    tabs.iter().map(|t| t.target_id.as_str()).collect()
}

#[tokio::test]
async fn isolated_handles_only_see_and_drive_their_own_tabs() {
    let Some(exe) = browser() else { return };
    let profile = std::env::temp_dir().join(format!("ghost-isolated-{}", std::process::id()));
    let opts = LaunchOptions {
        mode: LaunchMode::Headless,
        user_data_dir: profile.clone(),
        executable: Some(exe),
        ..LaunchOptions::default()
    };
    // The launching handle plays the user: an ordinary handle that sees everything.
    let user = Browser::launch(&opts).await.expect("launch headless browser");

    let outcome = async {
        let port = user.port();
        let human_tab = user.new_tab("about:blank").await?.target_id().to_string();
        let a = Browser::attach_isolated(port).await?;
        let b = Browser::attach_isolated(port).await?;
        assert!(a.is_isolated() && b.is_isolated());
        assert!(a.tabs().await?.is_empty(), "a fresh isolated handle sees no tabs");

        let a_tab = a.new_tab("about:blank").await?.target_id().to_string();
        let b_tab = b.new_tab("about:blank").await?.target_id().to_string();

        assert_eq!(ids(&a.tabs().await?), vec![a_tab.as_str()]);
        assert_eq!(ids(&b.tabs().await?), vec![b_tab.as_str()]);

        // B cannot attach to, find or close A's tab or the user's.
        for other in [&a_tab, &human_tab] {
            assert!(
                matches!(b.tab(other).await, Err(BrowserError::TabNotOwned(_))),
                "b attached to a tab it did not open"
            );
            assert!(
                matches!(b.close_tab(other).await, Err(BrowserError::TabNotOwned(_))),
                "b closed a tab it did not open"
            );
        }
        assert!(matches!(b.find_tab("about:blank").await, Ok(t) if t.target_id == b_tab));

        // The user's ordinary handle still sees every tab, and they are all still open.
        let all = user.tabs().await?;
        for id in [&human_tab, &a_tab, &b_tab] {
            assert!(ids(&all).contains(&id.as_str()), "tab {id} is missing");
        }

        // A closes its own tab; it leaves A's scope and the browser.
        a.close_tab(&a_tab).await?;
        assert!(a.tabs().await?.is_empty());
        assert!(!ids(&user.tabs().await?).contains(&a_tab.as_str()));
        Ok::<_, BrowserError>(())
    }
    .await;

    let _ = user.close().await;
    for _ in 0..20 {
        if std::fs::remove_dir_all(&profile).is_ok() || !profile.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    outcome.expect("isolated handles on a shared browser");
}
