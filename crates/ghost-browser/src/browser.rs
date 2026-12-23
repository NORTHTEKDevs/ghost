//! Browser-level operations: enumerate tabs, open and close them, attach sessions.

use crate::cdp::{field_str, Cdp};
use crate::error::{BrowserError, Result};
use crate::launch::{self, LaunchOptions, LaunchedBrowser};
use crate::tab::{Tab, TabInfo};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Mutex;

pub struct Browser {
    cdp: Cdp,
    info: LaunchedBrowser,
    /// True when ghost started this browser and is therefore responsible for
    /// shutting it down. Never true for an attached browser: killing the user's own
    /// browser because an automation finished would be indefensible.
    owned: bool,
    /// Set for a handle that may only see and drive the tabs it opened itself
    /// (`attach_isolated`). Several agents can then share one logged-in browser
    /// without reading, driving or closing the human's tabs or each other's.
    /// `None` is the ordinary handle that sees every tab.
    scope: Option<Mutex<HashSet<String>>>,
}

impl Browser {
    /// Launch a private browser instance and connect to it.
    pub async fn launch(opts: &LaunchOptions) -> Result<Self> {
        let info = launch::launch(opts).await?;
        let cdp = Cdp::connect_reconnecting(&info.ws_url, info.port).await?;
        Ok(Self { cdp, info, owned: true, scope: None })
    }

    /// Connect to a browser already running with `--remote-debugging-port=<port>`.
    pub async fn attach(port: u16) -> Result<Self> {
        let info = launch::attach(port).await?;
        let cdp = Cdp::connect_reconnecting(&info.ws_url, info.port).await?;
        Ok(Self { cdp, info, owned: false, scope: None })
    }

    /// `attach`, limited to the tabs this handle opens with `new_tab`. Tabs that
    /// were already open, and tabs other handles open, are left out of `tabs()`
    /// and `find_tab`, and `tab`/`close_tab` refuse them.
    pub async fn attach_isolated(port: u16) -> Result<Self> {
        let mut b = Self::attach(port).await?;
        b.scope = Some(Mutex::new(HashSet::new()));
        Ok(b)
    }

    pub fn is_isolated(&self) -> bool {
        self.scope.is_some()
    }

    /// The tab ids this handle opened, or `None` when it is not isolated.
    fn opened(&self) -> Option<std::sync::MutexGuard<'_, HashSet<String>>> {
        self.scope.as_ref().map(|m| m.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn ensure_in_scope(&self, target_id: &str) -> Result<()> {
        match self.opened() {
            Some(ids) if !ids.contains(target_id) => {
                Err(BrowserError::TabNotOwned(target_id.to_string()))
            }
            _ => Ok(()),
        }
    }

    pub fn port(&self) -> u16 {
        self.info.port
    }

    pub fn pid(&self) -> u32 {
        self.info.pid
    }

    /// True when the process is in this server's kill-on-close job.
    pub fn job_bound(&self) -> bool {
        self.info.job_bound
    }

    pub fn is_owned(&self) -> bool {
        self.owned
    }

    /// Every page target. Excludes service workers, extension pages, and the browser
    /// target itself, which are not things an agent means by "tab".
    pub async fn tabs(&self) -> Result<Vec<TabInfo>> {
        let r = self.cdp.call("Target.getTargets", json!({}), None).await?;
        let list = r.get("targetInfos").and_then(|t| t.as_array()).ok_or_else(|| {
            BrowserError::Protocol {
                method: "Target.getTargets".into(),
                detail: "no targetInfos array".into(),
            }
        })?;
        let opened = self.opened();
        Ok(list
            .iter()
            .filter(|t| t.get("type").and_then(|x| x.as_str()) == Some("page"))
            .map(|t| TabInfo {
                target_id: t.get("targetId").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
                title: t.get("title").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
                url: t.get("url").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
            })
            .filter(|t: &TabInfo| opened.as_ref().is_none_or(|ids| ids.contains(&t.target_id)))
            .collect())
    }

    /// Attach a session to an existing tab.
    ///
    /// `flatten: true` multiplexes the tab's session onto the one browser socket
    /// instead of opening a second connection per tab.
    pub async fn tab(&self, target_id: &str) -> Result<Tab> {
        self.ensure_in_scope(target_id)?;
        let r = self
            .cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
            )
            .await?;
        let session_id = field_str(&r, "sessionId", "Target.attachToTarget")?;
        let tab = Tab::new(self.cdp.clone(), session_id, target_id.to_string(), self.owned);
        tab.enable().await?;
        Ok(tab)
    }

    /// Open a new tab and attach to it.
    ///
    /// `background: true` so opening a tab never yanks the user's view - which also
    /// means several ghost processes can each open tabs without fighting over which
    /// one is in front.
    pub async fn new_tab(&self, url: &str) -> Result<Tab> {
        crate::error::ensure_not_stopped()?;
        let r = self
            .cdp
            .call(
                "Target.createTarget",
                json!({ "url": url, "background": true }),
                None,
            )
            .await?;
        let target_id = field_str(&r, "targetId", "Target.createTarget")?;
        if let Some(mut ids) = self.opened() {
            ids.insert(target_id.clone());
        }
        self.tab(&target_id).await
    }

    /// Close a tab. While the emergency stop is active, only in a browser
    /// Ghost launched: a tab of a browser Ghost only attached to is the
    /// human's, and stays.
    pub async fn close_tab(&self, target_id: &str) -> Result<()> {
        if !self.is_owned() {
            crate::error::ensure_not_stopped()?;
        }
        self.ensure_in_scope(target_id)?;
        self.cdp
            .call("Target.closeTarget", json!({ "targetId": target_id }), None)
            .await?;
        if let Some(mut ids) = self.opened() {
            ids.remove(target_id);
        }
        Ok(())
    }

    /// First tab whose URL or title contains `needle` (case-insensitive).
    pub async fn find_tab(&self, needle: &str) -> Result<TabInfo> {
        let n = needle.to_lowercase();
        self.tabs()
            .await?
            .into_iter()
            .find(|t| t.url.to_lowercase().contains(&n) || t.title.to_lowercase().contains(&n))
            .ok_or_else(|| BrowserError::TabNotFound(needle.to_string()))
    }

    /// Close a browser ghost launched. Attached browsers are left alone.
    pub async fn close(&self) -> Result<()> {
        if !self.owned {
            return Ok(());
        }
        // Ignore the result: Browser.close races with the socket dying, and a
        // transport error here just means the browser already went away.
        let _ = self.cdp.call("Browser.close", json!({}), None).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn attaching_to_a_dead_port_fails_fast() {
        let r = Browser::attach(1).await;
        assert!(r.is_err(), "attach to port 1 must not succeed");
    }
}
