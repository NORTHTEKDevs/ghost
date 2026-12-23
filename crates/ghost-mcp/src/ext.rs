//! Extended tool surface: browsers/tabs (CDP), isolated desktops, and the focus
//! policy. Kept in one module so the main dispatcher needs exactly two hooks -
//! `dispatch` and `schemas` - and the core file stays reviewable.
//!
//! Everything here is background by construction: CDP injects input into a
//! specific renderer (a tab need not be visible or focused), and an isolated
//! desktop is never displayed at all. Multiple ghost processes can each drive
//! their own browsers and desktops concurrently - ids, ports, and profiles are
//! per-process.

use ghost_session::GhostSession;
use serde_json::{json, Value};

/// True when `name` belongs to this module's surface. Used by the router to
/// decide whether to try `dispatch` before the legacy tool table.
pub fn owns(name: &str) -> bool {
    name.starts_with("ghost_browser_")
        || name.starts_with("ghost_tab_")
        || name.starts_with("ghost_desktop_")
        || matches!(name, "ghost_focus_policy" | "ghost_set_focus_policy" | "ghost_session_state")
}

/// One sentence an agent can act on, attached to every focus-policy report.
#[cfg(windows)]
fn focus_lock_note(locked: bool) -> &'static str {
    if locked {
        "locked: no tool call can raise this process above background, so plan on the routes that need no real input (ghost_window op=launch, ghost_browser_launch, anchored verbs). Only the operator unlocks it, with GHOST_FOCUS_LOCK=off in the server environment."
    } else {
        "unlocked by the operator: prefer_background/foreground may be set, and they drive the user's real cursor and keyboard. Raise only for a target with no background path and set background back afterwards."
    }
}

/// ghost_browser_attach `isolate`: absent means false; anything but a JSON
/// boolean is refused, so `"isolate": "true"` cannot quietly attach unisolated.
fn parse_isolate(p: &Value) -> Result<bool, String> {
    match p.get("isolate") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(format!(
            "ghost_browser_attach: isolate must be true or false, got {other}"
        )),
    }
}

/// The DevTools port for ghost_browser_attach. `as u16` wrapped 70000 to 4464.
fn parse_port(p: &Value) -> Result<u16, String> {
    let n = p["port"].as_u64().ok_or("missing param: port")?;
    u16::try_from(n)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("port out of range: {n} (1-65535)"))
}

/// `timeout_ms` for `tool`: `default` when absent, else an integer from 1 to
/// 600000. Anything else is invalid params, never a silent default.
fn timeout_ms_arg(p: &Value, tool: &str, default: u64) -> Result<u64, String> {
    const MAX_MS: u64 = 600_000;
    match &p["timeout_ms"] {
        Value::Null => Ok(default),
        v => v.as_u64().filter(|ms| (1..=MAX_MS).contains(ms)).ok_or_else(|| {
            format!("invalid params: {tool} timeout_ms must be an integer from 1 to {MAX_MS} (got {v})")
        }),
    }
}

/// How long ghost_tab_open waits for `url` to load: None = answer at once
/// (`wait:false`, or about:blank, which has nothing to load).
fn tab_open_wait(p: &Value, url: &str) -> Result<Option<u64>, String> {
    let wait = match &p["wait"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        v => return Err(format!("invalid params: ghost_tab_open wait must be true or false (got {v})")),
    };
    let timeout_ms = timeout_ms_arg(p, "ghost_tab_open", 30_000)?;
    let blank = url.trim().to_ascii_lowercase().starts_with("about:blank");
    Ok((wait && !blank).then_some(timeout_ms))
}

pub async fn dispatch(
    session: &GhostSession,
    method: &str,
    p: &Value,
) -> std::result::Result<Value, String> {
    match method {
        // ---- focus policy and self-check -----------------------------------
        #[cfg(windows)]
        "ghost_focus_policy" => Ok(json!({
            "policy": session.focus_policy(),
            "locked": session.focus_locked(),
            "note": focus_lock_note(session.focus_locked()),
        })),
        #[cfg(windows)]
        "ghost_set_focus_policy" => {
            let policy = req_str(p, "policy")?;
            let applied = session.set_focus_policy(&policy).map_err(|e| e.to_string())?;
            Ok(json!({ "policy": applied, "locked": session.focus_locked() }))
        }
        #[cfg(windows)]
        "ghost_session_state" => {
            let snap = ghost_session::engine::system::DesktopSnapshot::capture();
            Ok(json!({
                // The handle, not just the title: a window that merely retitles
                // itself (terminals do constantly) is not a stolen foreground.
                "foreground_hwnd": snap.foreground_hwnd,
                "foreground_window": snap.foreground_title,
                "cursor": [snap.cursor.0, snap.cursor.1],
                "policy": session.focus_policy(),
                "focus_locked": session.focus_locked(),
                "interference_audit": crate::audit::snapshot(),
            }))
        }

        // ---- browsers -------------------------------------------------------
        "ghost_browser_launch" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            let mode = p["mode"].as_str().unwrap_or("headless");
            let which = p["browser"].as_str();
            session
                .browser_launch_with(&id, mode, which)
                .await
                .map_err(|e| e.to_string())
        }
        "ghost_browser_attach" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            let port = parse_port(p)?;
            let isolate = parse_isolate(p)?;
            session.browser_attach(&id, port, isolate).await.map_err(|e| e.to_string())
        }
        "ghost_browser_close" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            session.browser_close(&id).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_browser_tabs" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            let tabs = session.browser_tabs(&id).await.map_err(|e| e.to_string())?;
            Ok(json!({ "tabs": tabs }))
        }
        "ghost_browser_list_installed" => {
            let found: Vec<Value> = ghost_browser::installed_browsers()
                .into_iter()
                .map(|(name, path)| json!({ "name": name, "path": path.display().to_string() }))
                .collect();
            Ok(json!({ "browsers": found }))
        }

        // ---- tabs -----------------------------------------------------------
        "ghost_tab_open" => {
            let (browser, _) = browser_ref(p);
            let url = p["url"].as_str().unwrap_or("about:blank");
            ghost_browser::policy::check_nav_url(url)?;
            let Some(timeout_ms) = tab_open_wait(p, url)? else {
                let tab = session.tab_open(&browser, url).await.map_err(|e| e.to_string())?;
                return Ok(json!({ "tab": tab, "background": true }));
            };
            let (tab, note, landed) = session
                .tab_open_loaded(&browser, url, timeout_ms)
                .await
                .map_err(|e| e.to_string())?;
            // A download or an empty reply is not an error, but no page loaded.
            let mut out = json!({ "tab": tab, "background": true, "loaded": note.is_none(), "url": landed });
            if let Some(note) = note {
                out["note"] = json!(note);
            }
            Ok(out)
        }
        "ghost_tab_close" => {
            let (browser, tab) = browser_tab(p)?;
            session.tab_close(&browser, &tab).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_tab_find" => {
            let (browser, _) = browser_ref(p);
            let query = req_str(p, "query")?;
            let info = session.tab_find(&browser, &query).await.map_err(|e| e.to_string())?;
            serde_json::to_value(info).map_err(|e| e.to_string())
        }
        "ghost_tab_navigate" => {
            let (browser, tab_id) = browser_tab(p)?;
            let url = req_str(p, "url")?;
            ghost_browser::policy::check_nav_url(&url)?;
            let timeout_ms = timeout_ms_arg(p, "ghost_tab_navigate", 30_000)?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            let note = tab.navigate(&url, timeout_ms).await.map_err(|e| e.to_string())?;
            let mut out = json!({ "ok": true, "background": true, "url": tab.url().await.unwrap_or_default() });
            if let Some(note) = note {
                out["note"] = json!(note);
            }
            Ok(out)
        }
        "ghost_tab_click" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = req_str(p, "selector")?;
            let timeout_ms = timeout_ms_arg(p, "ghost_tab_click", 10_000)?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.click(&selector, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        "ghost_tab_type" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = req_str(p, "selector")?;
            let text = req_str(p, "text")?;
            let clear = p["clear"].as_bool().unwrap_or(true);
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.type_text(&selector, &text, clear).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        "ghost_tab_press" => {
            let (browser, tab_id) = browser_tab(p)?;
            let key = req_str(p, "key")?;
            let modifiers = str_array(p, "modifiers");
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.press(&key, &modifiers).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        "ghost_tab_text" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = p["selector"].as_str().unwrap_or("");
            let max = ghost_browser::policy::resolve_max_chars(p.get("max_chars"))?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            let text = tab.text(selector).await.map_err(|e| e.to_string())?;
            Ok(cap_text_result("text", &text, max))
        }
        "ghost_tab_eval" => {
            let (browser, tab_id) = browser_tab(p)?;
            let expression = req_str(p, "expression")?;
            let max = ghost_browser::policy::resolve_max_chars(p.get("max_chars"))?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            // run_script, not eval: the agent's script is refused if a stop
            // arrived while the tab was being attached.
            let value = tab.run_script(&expression).await.map_err(|e| e.to_string())?;
            Ok(cap_value_result(value, max))
        }
        "ghost_tab_screenshot" => {
            let (browser, tab_id) = browser_tab(p)?;
            let full_page = p["full_page"].as_bool().unwrap_or(false);
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            let png = tab.screenshot(full_page).await.map_err(|e| e.to_string())?;
            Ok(json!({ "png_base64": base64_encode(&png), "background": true }))
        }
        "ghost_tab_describe" => {
            let (browser, tab_id) = browser_tab(p)?;
            let limit = p["limit"].as_u64().unwrap_or(120) as usize;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            Ok(json!({ "elements": tab.describe(limit).await.map_err(|e| e.to_string())? }))
        }
        "ghost_tab_scroll" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = p["selector"].as_str().unwrap_or("");
            let dx = p["dx"].as_f64().unwrap_or(0.0);
            let dy = p["dy"].as_f64().unwrap_or(400.0);
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.scroll(selector, dx, dy).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        "ghost_tab_select_option" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = req_str(p, "selector")?;
            let value = req_str(p, "value")?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.select_option(&selector, &value).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        "ghost_tab_wait_for" => {
            let (browser, tab_id) = browser_tab(p)?;
            let selector = req_str(p, "selector")?;
            let timeout_ms = timeout_ms_arg(p, "ghost_tab_wait_for", 15_000)?;
            let tab = session.tab(&browser, &tab_id).await.map_err(|e| e.to_string())?;
            tab.wait_for_selector(&selector, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }

        // ---- isolated desktops (Windows) ------------------------------------
        #[cfg(windows)]
        "ghost_desktop_create" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            session.desktop_create(&id).await.map_err(|e| e.to_string())
        }
        #[cfg(windows)]
        "ghost_desktop_close" => {
            let id = p["id"].as_str().unwrap_or("default").to_string();
            session.desktop_close(&id).await.map_err(|e| e.to_string())
        }
        #[cfg(windows)]
        "ghost_desktop_launch" => {
            let (id, _) = desktop_ref(p);
            let command = req_str(p, "command")?;
            let pid = session.desktop_launch(&id, &command).await.map_err(|e| e.to_string())?;
            Ok(json!({ "pid": pid, "invisible": true }))
        }
        #[cfg(windows)]
        "ghost_desktop_windows" => {
            let (id, _) = desktop_ref(p);
            let windows = session.desktop_windows(&id).await.map_err(|e| e.to_string())?;
            Ok(json!({ "windows": windows }))
        }
        #[cfg(windows)]
        "ghost_desktop_wait_for_window" => {
            let (id, _) = desktop_ref(p);
            let title = req_str(p, "title")?;
            let timeout_ms = timeout_ms_arg(p, "ghost_desktop_wait_for_window", 20_000)?;
            session
                .desktop_wait_for_window(&id, &title, timeout_ms)
                .await
                .map_err(|e| e.to_string())
        }
        #[cfg(windows)]
        "ghost_desktop_click" => {
            let (id, hwnd) = desktop_window(p)?;
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            let button = p["button"].as_str().unwrap_or("left");
            session
                .desktop_click(&id, hwnd, x, y, button)
                .await
                .map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        #[cfg(windows)]
        "ghost_desktop_scroll" => {
            let (id, hwnd) = desktop_window(p)?;
            let direction = p["direction"].as_str().unwrap_or("down");
            let amount = p["amount"].as_i64().unwrap_or(3) as i32;
            session
                .desktop_scroll(&id, hwnd, direction, amount)
                .await
                .map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        #[cfg(windows)]
        "ghost_desktop_type" => {
            let (id, hwnd) = desktop_window(p)?;
            let text = req_str(p, "text")?;
            session.desktop_type(&id, hwnd, &text).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        #[cfg(windows)]
        "ghost_desktop_press" => {
            let (id, hwnd) = desktop_window(p)?;
            let key = req_str(p, "key")?;
            session.desktop_press(&id, hwnd, &key).await.map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        #[cfg(windows)]
        "ghost_desktop_shortcut" => {
            let (id, hwnd) = desktop_window(p)?;
            let shortcut = req_str(p, "shortcut")?;
            session
                .desktop_shortcut(&id, hwnd, &shortcut)
                .await
                .map_err(|e| e.to_string())?;
            Ok(bg_ok())
        }
        #[cfg(windows)]
        "ghost_desktop_capture" => {
            let (id, hwnd) = desktop_window(p)?;
            let png = session.desktop_capture(&id, hwnd).await.map_err(|e| e.to_string())?;
            Ok(json!({ "png_base64": base64_encode(&png), "background": true }))
        }
        #[cfg(windows)]
        "ghost_desktop_describe" => {
            let (id, _) = desktop_ref(p);
            let window = p["window"].as_str();
            let els = session.desktop_describe(&id, window).await.map_err(|e| e.to_string())?;
            Ok(json!({ "elements": els }))
        }

        other => Err(format!("unknown extended tool: {other}")),
    }
}

/// Schemas for the extended surface, appended to the lean tools/list.
pub fn schemas() -> Vec<Value> {
    // The Windows-only desktop/focus tools extend this vec below; on other
    // platforms the extension is compiled out and the mut would be unused.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut tools = vec![
        json!({ "name": "ghost_browser_launch",
          "description": "Launch an isolated browser for background automation. Each id gets its own process, profile, and DevTools port, so concurrent ghost processes never collide. browser= chrome | comet | edge | brave (default: first installed). mode=headless (invisible, default) | windowed (a real browser window, started on a hidden desktop - never on your screen, never takes focus; use it only for sites that behave differently headless). Never launched on your own desktop: a new Chromium window takes the foreground on creation. Tabs are driven individually via ghost_tab_* without focusing the window or moving the cursor.",
          "inputSchema": { "type": "object", "properties": {
              "id": { "type": "string", "description": "Handle for later calls (default: 'default')" },
              "mode": { "type": "string", "enum": ["headless", "windowed"] },
              "browser": { "type": "string", "enum": ["chrome", "comet", "edge", "brave"] }
          }}}),
        json!({ "name": "ghost_browser_attach",
          "description": "Attach to a browser already running with --remote-debugging-port=<port> (use for the user's own logged-in browser). Ghost never closes a browser it did not start, and drives background tabs without switching the user's active tab. isolate=true limits this server to the tabs it opens itself, so several agents can share one logged-in browser without touching the user's tabs or each other's.",
          "inputSchema": { "type": "object", "required": ["port"], "properties": {
              "id": { "type": "string" }, "port": { "type": "integer" },
              "isolate": { "type": "boolean" }
          }}}),
        json!({ "name": "ghost_browser_close",
          "description": "Close a browser ghost launched (attached browsers are only disconnected).",
          "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }}}}),
        json!({ "name": "ghost_browser_tabs",
          "description": "List open tabs with target ids, titles, URLs.",
          "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }}}}),
        json!({ "name": "ghost_browser_list_installed",
          "description": "List Chromium-family browsers installed on this machine (chrome, comet, edge, brave).",
          "inputSchema": { "type": "object", "properties": {}}}),
        json!({ "name": "ghost_tab_open",
          "description": "Open a new background tab (never brings the tab or window to the front). Returns its id for the other ghost_tab_* tools. With an http(s) url it waits for the page to load, like ghost_tab_navigate, so the next read sees the page (loaded:true and the url it landed on; loaded:false with a note for a download or an empty reply). A page that fails to load or exceeds timeout_ms (the whole navigation) is an error, and the tab it opened is closed. wait=false answers at once, before the page loads. url must be http://, https:// or about:blank (default); file:, chrome:, data:, javascript: and the like are refused. http(s) to any host including localhost is allowed.",
          "inputSchema": { "type": "object", "properties": {
              "browser": { "type": "string" }, "url": { "type": "string" },
              "wait": { "type": "boolean", "description": "Wait for the page to load (default true; about:blank never waits)" },
              "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000, "description": "Load timeout when waiting, default 30000, max 600000" }
          }}}),
        json!({ "name": "ghost_tab_navigate",
          "description": "Navigate a tab and wait for load. Runs in a background tab; the user's view never changes. url must be http://, https:// or about:blank; every other scheme (file:, chrome:, data:, javascript:, ftp: ...) is refused. http(s) to any host including localhost is allowed. Returns an error (naming the net:: errorText) when the page fails to load, e.g. DNS failure or refused connection.",
          "inputSchema": { "type": "object", "required": ["tab", "url"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "url": { "type": "string" },
              "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000, "description": "Load timeout, default 30000, max 600000" }
          }}}),
        json!({ "name": "ghost_tab_click",
          "description": "Click an element by CSS selector via a trusted synthetic mouse event inside the tab's renderer. ~1-2ms; no cursor movement; works in a tab that is not in front.",
          "inputSchema": { "type": "object", "required": ["tab", "selector"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "selector": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000 }
          }}}),
        json!({ "name": "ghost_tab_type",
          "description": "Focus an element by CSS selector and type into it. Layout-independent; does not touch the user's keyboard.",
          "inputSchema": { "type": "object", "required": ["tab", "selector", "text"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "selector": { "type": "string" }, "text": { "type": "string" },
              "clear": { "type": "boolean", "description": "Clear the field first (default true)" }
          }}}),
        json!({ "name": "ghost_tab_press",
          "description": "Send a key (Enter, Tab, ArrowDown, a, ...) to the tab's focused element. modifiers: Alt/Ctrl/Meta/Shift.",
          "inputSchema": { "type": "object", "required": ["tab", "key"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "key": { "type": "string" },
              "modifiers": { "type": "array", "items": { "type": "string" }}
          }}}),
        json!({ "name": "ghost_tab_text",
          "description": "Visible text of an element, or the whole page when selector is omitted. Prefer over screenshots for reading content.",
          "inputSchema": { "type": "object", "required": ["tab"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" }, "selector": { "type": "string" },
              "max_chars": { "type": "integer", "description": "Cap on returned characters (default 100000, max 2000000). When cut, the result carries truncated:true and original_length." }
          }}}),
        json!({ "name": "ghost_tab_eval",
          "description": "Evaluate a JavaScript expression in the tab and return its value (awaits promises). The serialized result is capped at max_chars; when cut, value is the cut JSON string with truncated:true and original_length.",
          "inputSchema": { "type": "object", "required": ["tab", "expression"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" }, "expression": { "type": "string" },
              "max_chars": { "type": "integer", "description": "Cap on the serialized result in characters (default 100000, max 2000000)." }
          }}}),
        json!({ "name": "ghost_tab_screenshot",
          "description": "PNG of a tab, rendered by that tab regardless of whether it is in front or focused.",
          "inputSchema": { "type": "object", "required": ["tab"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "full_page": { "type": "boolean" }
          }}}),
        json!({ "name": "ghost_tab_describe",
          "description": "Structured list of visible interactive elements with selectors and coordinates. Prefer this over screenshots for deciding what to click.",
          "inputSchema": { "type": "object", "required": ["tab"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" }, "limit": { "type": "integer" }
          }}}),
        json!({ "name": "ghost_tab_scroll",
          "description": "Scroll a tab or a scrollable element inside it.",
          "inputSchema": { "type": "object", "required": ["tab"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "selector": { "type": "string" }, "dx": { "type": "number" }, "dy": { "type": "number" }
          }}}),
        json!({ "name": "ghost_tab_select_option",
          "description": "Choose an option in a <select>, firing the input/change events a real choice fires.",
          "inputSchema": { "type": "object", "required": ["tab", "selector", "value"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "selector": { "type": "string" }, "value": { "type": "string" }
          }}}),
        json!({ "name": "ghost_tab_wait_for",
          "description": "Wait until a CSS selector matches an element in the tab.",
          "inputSchema": { "type": "object", "required": ["tab", "selector"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" },
              "selector": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000 }
          }}}),
        json!({ "name": "ghost_tab_close",
          "description": "Close a tab by id.",
          "inputSchema": { "type": "object", "required": ["tab"], "properties": {
              "browser": { "type": "string" }, "tab": { "type": "string" }
          }}}),
        json!({ "name": "ghost_tab_find",
          "description": "Find a tab whose URL or title contains a substring.",
          "inputSchema": { "type": "object", "required": ["query"], "properties": {
              "browser": { "type": "string" }, "query": { "type": "string" }
          }}}),
    ];
    #[cfg(windows)]
    {
        tools.extend([
            json!({ "name": "ghost_focus_policy",
              "description": "Report the focus policy (background = never touches the user's mouse, keyboard or foreground; prefer_background; foreground) and whether it is locked. locked:true (the default) means this process cannot be raised above background by any tool call - only the operator can, with GHOST_FOCUS_LOCK=off in the server's environment - so do not plan on real input: launch apps with ghost_window op=launch and browsers with ghost_browser_launch and drive them anchored.",
              "inputSchema": { "type": "object", "properties": {}}}),
            json!({ "name": "ghost_set_focus_policy",
              "description": "Set the focus policy. 'background' is always accepted and is the default. 'prefer_background' and 'foreground' let Ghost drive the user's real cursor and keyboard and are REFUSED while the lock is on (the default; see ghost_focus_policy). Do not retry a refusal: the error names the route that needs no policy (ghost_window op=launch, ghost_browser_launch). When the operator has unlocked the process, raise it only for a target with no background path and set it back afterwards.",
              "inputSchema": { "type": "object", "required": ["policy"], "properties": {
                  "policy": { "type": "string", "enum": ["background", "prefer_background", "foreground"] }
              }}}),
            json!({ "name": "ghost_session_state",
              "description": "The window the user is working in (handle + title), the real cursor position, the focus policy and lock, and the interference audit (foreground changes with no human input while a tool was in flight). Call before/after a batch of actions to verify nothing was disturbed; compare foreground_hwnd, since titles change on their own.",
              "inputSchema": { "type": "object", "properties": {}}}),
            json!({ "name": "ghost_desktop_create",
              "description": "Create an isolated Windows desktop - apps launched onto it NEVER appear on the user's screen (the desktop-app equivalent of headless). Usually unnecessary: under the default background policy ghost_window op=launch already starts apps on the hidden desktop 'auto' and the ordinary verbs (ghost_see/find/act/key/scroll with window=<title>) drive them there. UIA, window messages, and capture all work; real SendInput does not (OS boundary).",
              "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }}}}),
            json!({ "name": "ghost_desktop_close",
              "description": "Destroy an isolated desktop, terminating any processes still on it (they have no visible window to close).",
              "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }}}}),
            json!({ "name": "ghost_desktop_launch",
              "description": "Launch a program onto a specific isolated desktop (ghost_window op=launch does this automatically onto 'auto' under the background policy and anchors the window). Windows cannot move an existing window there - launch is the only entry.",
              "inputSchema": { "type": "object", "required": ["command"], "properties": {
                  "desktop": { "type": "string" }, "command": { "type": "string" }
              }}}),
            json!({ "name": "ghost_desktop_windows",
              "description": "Visible windows on an isolated desktop, with handles for the other desktop tools.",
              "inputSchema": { "type": "object", "properties": { "desktop": { "type": "string" }}}}),
            json!({ "name": "ghost_desktop_wait_for_window",
              "description": "Wait for a window with a matching title to appear on an isolated desktop.",
              "inputSchema": { "type": "object", "required": ["title"], "properties": {
                  "desktop": { "type": "string" }, "title": { "type": "string" },
                  "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 600000 }
              }}}),
            json!({ "name": "ghost_desktop_click",
              "description": "Click a client-area point in a window on an isolated desktop. button=left|right|double.",
              "inputSchema": { "type": "object", "required": ["hwnd", "x", "y"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" },
                  "x": { "type": "integer" }, "y": { "type": "integer" },
                  "button": { "type": "string", "enum": ["left", "right", "double"] }
              }}}),
            json!({ "name": "ghost_desktop_scroll",
              "description": "Scroll a window on an isolated desktop.",
              "inputSchema": { "type": "object", "required": ["hwnd"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" },
                  "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                  "amount": { "type": "integer" }
              }}}),
            json!({ "name": "ghost_desktop_type",
              "description": "Type into a window on an isolated desktop.",
              "inputSchema": { "type": "object", "required": ["hwnd", "text"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" },
                  "text": { "type": "string" }
              }}}),
            json!({ "name": "ghost_desktop_press",
              "description": "Send a key to a window on an isolated desktop.",
              "inputSchema": { "type": "object", "required": ["hwnd", "key"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" },
                  "key": { "type": "string" }
              }}}),
            json!({ "name": "ghost_desktop_shortcut",
              "description": "Editing shortcut (undo/cut/copy/paste/select_all, or 'Ctrl+Z' style) via the standard control messages - faked modifier keys would type a literal character instead.",
              "inputSchema": { "type": "object", "required": ["hwnd", "shortcut"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" },
                  "shortcut": { "type": "string" }
              }}}),
            json!({ "name": "ghost_desktop_capture",
              "description": "PNG of a window on an isolated desktop - the only way to see what an invisible app is doing.",
              "inputSchema": { "type": "object", "required": ["hwnd"], "properties": {
                  "desktop": { "type": "string" }, "hwnd": { "type": "integer" }
              }}}),
            json!({ "name": "ghost_desktop_describe",
              "description": "Interactive elements of an app on an isolated desktop via UIA. Prefer over capture-and-guess: UI Automation works on a non-displayed desktop.",
              "inputSchema": { "type": "object", "properties": {
                  "desktop": { "type": "string" }, "window": { "type": "string" }
              }}}),
        ]);
    }
    tools
}

// ---------------------------------------------------------------------------

fn req_str(p: &Value, key: &str) -> std::result::Result<String, String> {
    p[key]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("missing param: {key}"))
}

fn browser_ref(p: &Value) -> (String, String) {
    (
        p["browser"].as_str().unwrap_or("default").to_string(),
        p["tab"].as_str().unwrap_or_default().to_string(),
    )
}

fn browser_tab(p: &Value) -> std::result::Result<(String, String), String> {
    let (browser, tab) = browser_ref(p);
    if tab.is_empty() {
        return Err("missing param: tab (get one from ghost_tab_open or ghost_browser_tabs)".into());
    }
    Ok((browser, tab))
}

#[cfg(windows)]
fn desktop_ref(p: &Value) -> (String, isize) {
    (
        p["desktop"].as_str().unwrap_or("default").to_string(),
        p["hwnd"].as_i64().unwrap_or(0) as isize,
    )
}

#[cfg(windows)]
fn desktop_window(p: &Value) -> std::result::Result<(String, isize), String> {
    let (id, hwnd) = desktop_ref(p);
    if hwnd == 0 {
        return Err("missing param: hwnd (get one from ghost_desktop_windows or \
                    ghost_desktop_wait_for_window)"
            .into());
    }
    Ok((id, hwnd))
}

/// Optional string array parameter, tolerant of a bare string.
fn str_array(p: &Value, key: &str) -> Vec<String> {
    match &p[key] {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 3) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 { TABLE[((b1 & 0xf) << 2) | (b2 >> 6)] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[b2 & 0x3f] as char } else { '=' });
    }
    out
}

/// `{key: text}`, cut to `max` chars with `truncated:true` and the original
/// length when it was cut.
fn cap_text_result(key: &str, text: &str, max: usize) -> Value {
    match ghost_browser::policy::truncate_chars(text, max) {
        (t, None) => json!({ key: t }),
        (t, Some(orig)) => json!({ key: t, "truncated": true, "original_length": orig }),
    }
}

/// An eval result as-is when its serialized form fits `max` chars; otherwise
/// the serialized string, cut, with `truncated:true` and the original length.
fn cap_value_result(value: Value, max: usize) -> Value {
    let serialized = value.to_string();
    match ghost_browser::policy::truncate_chars(&serialized, max) {
        (_, None) => json!({ "value": value }),
        (t, Some(orig)) => json!({ "value": t, "truncated": true, "original_length": orig }),
    }
}

fn bg_ok() -> Value {
    json!({ "ok": true, "background": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_and_tab_arguments_name_what_is_missing() {
        assert_eq!(req_str(&json!({"url": "https://a"}), "url"), Ok("https://a".to_string()));
        for p in [json!({}), json!({"url": 5}), json!({"url": null})] {
            assert_eq!(req_str(&p, "url"), Err("missing param: url".to_string()), "{p}");
        }
        assert_eq!(browser_tab(&json!({"tab": "t1"})), Ok(("default".to_string(), "t1".to_string())));
        assert_eq!(browser_tab(&json!({"browser": "b2", "tab": "t1"})), Ok(("b2".to_string(), "t1".to_string())));
        for p in [json!({}), json!({"tab": ""}), json!({"tab": 7})] {
            let e = browser_tab(&p).expect_err(&p.to_string());
            assert!(e.starts_with("missing param: tab"), "{e}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn desktop_window_requires_a_nonzero_hwnd() {
        assert_eq!(desktop_window(&json!({"hwnd": 42})), Ok(("default".to_string(), 42)));
        assert_eq!(desktop_window(&json!({"desktop": "d1", "hwnd": 42})), Ok(("d1".to_string(), 42)));
        for p in [json!({}), json!({"hwnd": 0}), json!({"hwnd": "42"})] {
            let e = desktop_window(&p).expect_err(&p.to_string());
            assert!(e.starts_with("missing param: hwnd"), "{e}");
        }
    }

    #[test]
    fn str_array_accepts_an_array_or_a_bare_string() {
        assert_eq!(str_array(&json!({"k": ["a", "b"]}), "k"), ["a", "b"]);
        assert_eq!(str_array(&json!({"k": "a"}), "k"), ["a"]);
        assert_eq!(str_array(&json!({"k": ["a", 1, null, "b"]}), "k"), ["a", "b"]);
        assert!(str_array(&json!({}), "k").is_empty());
        assert!(str_array(&json!({"k": 3}), "k").is_empty());
    }

    #[test]
    fn ownership_covers_every_advertised_tool() {
        // A tool advertised in schemas() but not claimed by owns() would be
        // routed to the legacy table and answered "unknown method".
        for t in schemas() {
            let name = t["name"].as_str().unwrap();
            assert!(owns(name), "'{name}' is advertised but not owned by ext");
        }
    }

    /// ghost_tab_open waits for the load by default (30 s); `wait:false` keeps
    /// the old immediate answer; about:blank never waits; bad values are
    /// invalid params rather than silently defaulted.
    #[test]
    fn tab_open_wait_arguments() {
        let url = "https://example.com/";
        assert_eq!(tab_open_wait(&json!({}), url), Ok(Some(30_000)));
        assert_eq!(tab_open_wait(&json!({ "timeout_ms": 5000 }), url), Ok(Some(5000)));
        assert_eq!(tab_open_wait(&json!({ "wait": false }), url), Ok(None));
        assert_eq!(tab_open_wait(&json!({}), "about:blank"), Ok(None));
        assert_eq!(tab_open_wait(&json!({}), "About:Blank#x"), Ok(None));
        for bad in [json!({ "wait": "no" }), json!({ "timeout_ms": 0 }), json!({ "timeout_ms": -1 }),
                    json!({ "timeout_ms": 600_001 }), json!({ "timeout_ms": "5000" })] {
            let e = tab_open_wait(&bad, url).expect_err(&bad.to_string());
            assert!(e.starts_with("invalid params: ghost_tab_open"), "{e}");
        }
        assert_eq!(tab_open_wait(&json!({ "timeout_ms": 600_000 }), url), Ok(Some(600_000)));
    }

    /// ghost_tab_navigate used `as_u64().unwrap_or(30_000)`: 0 timed out at
    /// once, and -1 or "5000" silently became 30 s. It now validates exactly
    /// like ghost_tab_open.
    #[test]
    fn tab_navigate_timeout_arguments() {
        let nav = "ghost_tab_navigate";
        assert_eq!(timeout_ms_arg(&json!({}), nav, 30_000), Ok(30_000));
        assert_eq!(timeout_ms_arg(&json!({ "timeout_ms": 5000 }), nav, 30_000), Ok(5000));
        assert_eq!(timeout_ms_arg(&json!({ "timeout_ms": 600_000 }), nav, 30_000), Ok(600_000));
        for bad in [json!({ "timeout_ms": 0 }), json!({ "timeout_ms": -1 }),
                    json!({ "timeout_ms": 600_001 }), json!({ "timeout_ms": "5000" })] {
            let e = timeout_ms_arg(&bad, nav, 30_000).expect_err(&bad.to_string());
            assert!(e.starts_with("invalid params: ghost_tab_navigate timeout_ms"), "{e}");
        }
    }

    /// ghost_tab_click, ghost_tab_wait_for and ghost_desktop_wait_for_window
    /// had the same unwrap_or: "5000" or -1 became the default, 0 timed out at
    /// once, and u64::MAX was an unbounded wait. Each keeps its own default.
    #[test]
    fn sibling_timeouts_keep_their_defaults_and_reject_bad_values() {
        for (tool, default) in [("ghost_tab_click", 10_000), ("ghost_tab_wait_for", 15_000),
                                ("ghost_desktop_wait_for_window", 20_000)] {
            assert_eq!(timeout_ms_arg(&json!({}), tool, default), Ok(default));
            assert_eq!(timeout_ms_arg(&json!({ "timeout_ms": 250 }), tool, default), Ok(250));
            for bad in [json!({ "timeout_ms": 0 }), json!({ "timeout_ms": "5000" }),
                        json!({ "timeout_ms": u64::MAX })] {
                let e = timeout_ms_arg(&bad, tool, default).expect_err(&bad.to_string());
                assert!(e.starts_with(&format!("invalid params: {tool} timeout_ms")), "{e}");
            }
        }
    }

    /// `port as u16` wrapped 70000 to 4464 and attached to whatever listened there.
    #[test]
    fn an_out_of_range_attach_port_is_refused() {
        let e = parse_port(&json!({ "port": 70000 })).expect_err("wraps otherwise");
        assert!(e.contains("port out of range"), "{e}");
        assert!(parse_port(&json!({ "port": 0 })).is_err());
        assert!(parse_port(&json!({})).is_err());
        assert_eq!(parse_port(&json!({ "port": 9222 })), Ok(9222));
    }

    #[test]
    fn attach_isolate_is_a_strict_boolean() {
        assert_eq!(parse_isolate(&json!({})), Ok(false));
        assert_eq!(parse_isolate(&json!({ "isolate": null })), Ok(false));
        assert_eq!(parse_isolate(&json!({ "isolate": true })), Ok(true));
        assert_eq!(parse_isolate(&json!({ "isolate": false })), Ok(false));
        for bad in [json!("true"), json!(1), json!("yes")] {
            let e = parse_isolate(&json!({ "isolate": bad })).expect_err("not a boolean");
            assert!(e.contains("isolate must be true or false"), "{e}");
        }
    }

    #[test]
    fn every_schema_has_name_and_input() {
        for t in schemas() {
            assert!(t["name"].as_str().is_some());
            assert!(t["inputSchema"]["type"] == "object");
        }
    }

    #[test]
    fn oversize_text_and_eval_results_are_capped_and_flagged() {
        let big = "x".repeat(300_000);
        let r = cap_text_result("text", &big, 100_000);
        assert_eq!(r["text"].as_str().unwrap().len(), 100_000);
        assert_eq!(r["truncated"], true);
        assert_eq!(r["original_length"], 300_000);
        let small = cap_text_result("text", "hi", 100_000);
        assert_eq!(small, json!({ "text": "hi" }));

        let v = cap_value_result(json!(big), 1000);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["value"].as_str().unwrap().chars().count(), 1000);
        assert_eq!(v["original_length"], 300_002, "serialized length includes the quotes");
        // An object that fits keeps its structure.
        assert_eq!(cap_value_result(json!({ "a": 1 }), 1000), json!({ "value": { "a": 1 } }));
    }

    #[test]
    fn text_and_eval_schemas_document_max_chars() {
        for t in schemas() {
            let name = t["name"].as_str().unwrap();
            if name == "ghost_tab_text" || name == "ghost_tab_eval" {
                let d = t["inputSchema"]["properties"]["max_chars"]["description"].as_str().unwrap_or("");
                assert!(d.contains("100000") && d.contains("2000000"), "{name}: {d}");
            }
        }
    }

    #[test]
    fn base64_matches_rfc_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
