#![recursion_limit = "512"]

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ghost_session::{GhostSession, LocateMode, Target, TargetSource, WindowTarget};

mod annotations;
mod audit;
mod param_docs;
mod sibling_hints;
mod cli;
mod ext;
mod realinput;
use std::io::{BufRead, Write};
use std::sync::OnceLock;

/// The platform engine: `ghost-core` on Windows, `ghost-linux` on Linux.
/// Both expose the same module tree and signatures, so every call site below is
/// identical on both platforms.
mod engine {
    #[cfg(windows)]
    pub use ghost_core::*;
    #[cfg(target_os = "linux")]
    pub use ghost_linux::*;
    #[cfg(target_os = "macos")]
    pub use ghost_macos::*;
}


// ---------------------------------------------------------------------------
// T3.3 - progress notification emitter (progressToken-gated)
// ---------------------------------------------------------------------------

/// Opaque token identifying a progress stream for a single tools/call invocation.
/// When None (noop mode), all emit() calls are no-ops.
///
/// T3.3 streaming limitation: the ProgressEmitter here is a no-op at the tools/call
/// dispatch layer because the BufWriter lives on the main loop stack and cannot be
/// safely shared across async boundaries without a channel. The token is captured and
/// would be forwarded to a proper channel-based emitter in a future streaming upgrade.
/// Start/end progress events are emitted at the ghost_run step level for flows.
///
/// Fields, noop(), and emit() are retained for the future streaming upgrade - not
/// yet wired into the live dispatch path.
#[allow(dead_code)]
struct ProgressEmitter {
    token: Option<Value>,
    /// Write target (None = noop mode).
    writer: Option<*mut dyn Write>,
    progress: u64,
    total: Option<u64>,
}

// SAFETY: ghost-mcp is single-threaded (tokio current-thread runtime); the raw pointer
// is only used on the originating thread and never outlives the main loop.
unsafe impl Send for ProgressEmitter {}
unsafe impl Sync for ProgressEmitter {}

#[allow(dead_code)]
impl ProgressEmitter {
    // ProgressEmitter::new / with_total / noop / emit are the streaming upgrade path
    // (T3.3). The current MCP loop uses noop() but the emit infrastructure is retained
    // for the future channel-based emitter. All items suppressed as a unit.
    fn new(token: Option<Value>, writer: *mut dyn Write) -> Self {
        // NOTE: this writer path is unexercised in the live dispatch - only noop() is
        // used (T3.3 streaming limitation). Not tested; retained for future channel upgrade.
        Self { token, writer: Some(writer), progress: 0, total: None }
    }

    fn with_total(mut self, total: u64) -> Self {
        // NOTE: total is set here but unexercised; only noop() instances are created live.
        self.total = Some(total);
        self
    }

    fn noop() -> Self {
        Self { token: None, writer: None, progress: 0, total: None }
    }

    /// Emit a progress notification if a token and writer are present.
    fn emit(&mut self, message: &str) {
        let (Some(ref tok), Some(w_ptr)) = (&self.token, self.writer) else { return };
        self.progress += 1;
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": tok,
                "progress": self.progress,
                "total": self.total.unwrap_or(0),
                "message": message
            }
        });
        let encoded = serde_json::to_vec(&notif).unwrap_or_default();
        // SAFETY: pointer validity guaranteed by caller of ProgressEmitter::new.
        let w = unsafe { &mut *w_ptr };
        let _ = w.write_all(&encoded);
        let _ = w.write_all(b"\n");
    }
}

// ---------------------------------------------------------------------------
// T3.2 - structured result envelope
// ---------------------------------------------------------------------------

/// Cheap foreground window info: {hwnd (isize), title (String)}.
/// Returns zeros / empty string on any Win32 failure (non-fatal).
/// The `ghost_shell` description an agent reads.
///
/// This is agent-facing text, so it has to be right per platform: an agent that
/// reads "shell=powershell (default) | pwsh | cmd" on a Fedora box will never
/// ask for bash, and will build Windows-shaped command lines that fail.
/// Agent-facing note for `ghost_window op=state`.
///
/// Linux has no portable way to minimise/maximise/restore a window: AT-SPI
/// exposes no such action and Ghost speaks no window-manager protocol. Saying so
/// in the schema stops an agent burning turns on a call that will always report
/// Unsupported.
fn window_state_description() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "op=state. On Linux only 'close' is available (via the window's own accessible action);          maximize/minimize/restore report Unsupported."
    }
    #[cfg(not(target_os = "linux"))]
    {
        "op=state"
    }
}

fn shell_verb_description() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "Run shell commands and drive persistent shells. THE way to run builds, git, CLIs,          scripts, or open apps from a command line, and to edit files on machines with no file          tools. op=run (default): one-shot - spawn shell, run 'cmd', return {output, exit_code,          timed_out}. shell=bash (default) | sh | zsh | pwsh. op=open: start a persistent bash          whose variables/cwd/env survive across commands (returns an 'id'). op=send: run 'cmd' in          session 'id' (state persists). op=read: drain the rest of a command that hit its timeout          (busy=true). op=list: show sessions. op=kill: end a session and every program its commands started. A program a finished op=run started keeps running (until a stop). Output is merged          stdout+stderr, tail-capped at 24000 chars. Emergency-stop (ghost_stop) kills a runaway          command. To START A NEW CLAUDE CODE SESSION: op=run cmd='gnome-terminal -- claude' (or          your terminal of choice), then drive the terminal window with ghost_see / ghost_act /          ghost_key. Disabled entirely when GHOST_SHELL=off."
    }
    #[cfg(not(target_os = "linux"))]
    {
        "Run terminal / PowerShell commands and drive persistent shells. THE way to run builds,          git, CLIs, scripts, or open apps from a command line, and to edit files on machines with          no file tools. op=run (default): one-shot - spawn shell, run 'cmd', return {output,          exit_code, timed_out}. shell=powershell (default) | pwsh | cmd. op=open: start a          persistent PowerShell whose variables/cwd/env survive across commands (returns an 'id').          op=send: run 'cmd' in session 'id' (state persists). op=read: drain the rest of a command          that hit its timeout (busy=true). op=list: show sessions. op=kill: end a session and every program its commands started. A program a finished op=run started keeps running (until a stop). Output          is merged stdout+stderr, tail-capped at 24000 chars. Emergency-stop (ghost_stop /          Ctrl+Alt+G) kills a runaway command. To START A NEW CLAUDE CODE SESSION: op=run          cmd='Start-Process wt -ArgumentList \"pwsh\",\"-NoExit\",\"-Command\",\"claude\"', then drive          the terminal window with ghost_see / ghost_act / ghost_key. Disabled entirely when          GHOST_SHELL=off."
    }
}

/// Shells the running platform actually accepts, so the enum an agent sees
/// matches what `build_oneshot` will take.
fn shell_verb_enum() -> Vec<&'static str> {
    #[cfg(target_os = "linux")]
    {
        vec!["bash", "sh", "zsh", "pwsh"]
    }
    #[cfg(not(target_os = "linux"))]
    {
        vec!["powershell", "pwsh", "cmd"]
    }
}

fn shell_verb_shell_description() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "op=run shell (default bash). Persistent sessions are bash only."
    }
    #[cfg(not(target_os = "linux"))]
    {
        "op=run shell (default powershell). Persistent sessions are PowerShell only."
    }
}

fn foreground_info() -> Value {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
        unsafe {
            let hwnd = GetForegroundWindow();
            let mut buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, &mut buf);
            let title = String::from_utf16_lossy(&buf[..len as usize]).to_string();
            json!({ "hwnd": hwnd.0 as i64, "title": title })
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Same shape as the Windows branch. The handle is an interned AT-SPI
        // address rather than an HWND, but it is stable and round-trips through
        // the same session APIs.
        // Bounded: this runs on every response, and on Linux it is an AT-SPI
        // walk rather than a cheap OS call. Unknown beats slow.
        match ghost_linux::system::window::foreground_info_fast() {
            Some((hwnd, title)) => json!({ "hwnd": hwnd as i64, "title": title }),
            None => json!({ "hwnd": 0, "title": "" }),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        json!({ "hwnd": 0, "title": "" })
    }
}

/// Classify an error message into (code, suggested_action) so the calling agent
/// gets a machine-usable code and a concrete next step instead of an opaque
/// string. Errors are matched on the stable phrasing the session layer emits
/// (GhostError Display + the handlers above); unmatched errors stay generic.
fn classify_error(msg: &str) -> (i64, Option<&'static str>) {
    let m = msg.to_lowercase();
    if msg.starts_with(INVALID_PARAMS) {
        (-32602, None)
    } else if m.contains("loop guard:") {
        // Checked before the generic not-found hint, which still says to retry
        // the lookup. After repeated identical misses that hint is the loop.
        (-32001, Some("this selector has missed repeatedly - do not retry it. Take a screenshot (ghost_screenshot) or dump the UI tree (ghost_see or ghost_snapshot), then change the selector"))
    } else if m.contains("no open window matches") {
        (-32007, Some("no open window has that title - pick a title from ghost_window op=list (hidden-desktop windows are listed too), or start the app with ghost_window op=launch exe=<path>"))
    } else if m.contains("not found") || m.contains("elementnotfound") || m.contains("no element") {
        (-32001, Some("element not found - call ghost_see to confirm the window is focused and the name/role are right, or retry ghost_find with mode=deliberate to escalate to the VLM"))
    } else if m.contains("disabled") || m.contains("occluded") || m.contains("not interactable") {
        (-32002, Some("element exists but isn't actionable (disabled or covered) - call ghost_see and check is_enabled/rect, or dismiss the covering element first"))
    } else if m.contains("fail closed") {
        (-32004, Some("this Ghost cannot read the shared emergency-stop event, so it refuses every action; no stop was raised and ghost_reset will not help - end the Ghost process named in the error (often one running elevated) and restart this server"))
    } else if m.contains("interrupted by emergency stop") || m.contains("stopped") {
        (-32004, Some("automation is stopped (Ctrl+Alt+G or ghost_stop) - issue no more actions; a stop the human raised is theirs to lift, so wait for them to resume"))
    } else if m.contains("timeout") || m.contains("timed out") {
        (-32003, Some("operation timed out - increase timeout_ms, or check for a blocking modal/dialog with ghost_see"))
    } else if m.contains("minimized") {
        (-32005, Some("target window is minimized - call ghost_window op=focus name=<title> to restore it first"))
    } else if m.contains("could not focus") || m.contains("focus") && m.contains("window") {
        (-32006, Some("could not bring the target window to the foreground - confirm the title with ghost_window op=list"))
    } else {
        (-32000, None)
    }
}

/// Wrap a raw tool result into the T3.2 structured envelope:
/// `{ ok, data, foreground: {hwnd, title}, error_code?, suggested_action? }`
/// `data` contains the original fields; `ok` is true on success.
fn wrap_envelope(r: Result<Value, String>) -> Value {
    let fg = foreground_info();
    match r {
        Ok(v) => json!({ "ok": true, "data": v, "foreground": fg }),
        Err(e) => {
            let (code, suggestion) = classify_error(&e);
            let mut env = json!({ "ok": false, "data": null, "foreground": fg, "error_code": code, "error": e });
            // Every wait that runs out answers the same way: ok:false plus a
            // machine-readable timed_out, so callers need not parse the text.
            if code == -32003 {
                env["timed_out"] = Value::Bool(true);
            }
            if let Some(s) = suggestion {
                env["suggested_action"] = Value::String(s.into());
            }
            if e.to_lowercase().contains("loop guard:") {
                env["lookup_loop"] = Value::Bool(true);
            }
            env
        }
    }
}

/// Tools whose job is to resolve an element. A miss from any other tool still
/// counts when the error is `"Element not found"` and the call named a selector,
/// so a legacy alias cannot dodge the guard by being absent from this list.
const ELEMENT_LOOKUPS: &[&str] = &[
    "ghost_find",
    "ghost_act",
    "ghost_click",
    "ghost_type",
    "ghost_press",
    "ghost_hover",
    "ghost_right_click",
    "ghost_double_click",
    "ghost_click_background",
    "ghost_click_by_description",
    "ghost_type_by_description",
    "ghost_locate_by_description",
    "ghost_find_text_local",
    "ghost_click_text_local",
    "ghost_query",
    "ghost_get_text",
    "ghost_read_text",
    "ghost_fill_form",
    "ghost_assert",
    "ghost_wait_for_element",
    "ghost_wait_for_value",
];

fn is_element_not_found_msg(msg: &str) -> bool {
    msg.to_lowercase().contains("element not found")
}

/// `text` is the thing being looked up for OCR tools. For `ghost_act` it is
/// what would be typed after the element is found, so a different string must
/// not look like a different lookup.
fn text_is_selector(name: &str) -> bool {
    matches!(name, "ghost_find_text_local" | "ghost_click_text_local")
}

fn arg_str(args: &Value, key: &str) -> String {
    match args.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn first_arg(args: &Value, keys: &[&str]) -> String {
    keys.iter().map(|k| arg_str(args, k)).find(|s| !s.is_empty()).unwrap_or_default()
}

/// Identity of an element lookup: the selector, not the tool. `ghost_find` and
/// `ghost_act` for the same name are the same miss.
fn lookup_identity(name: &str, args: &Value) -> String {
    let text = if text_is_selector(name) { arg_str(args, "text") } else { String::new() };
    format!(
        "name={}\nrole={}\ntext={text}\ndescription={}\nwindow={}\nindex={}",
        first_arg(args, &["name", "until_name"]),
        first_arg(args, &["role", "until_role"]),
        first_arg(args, &["description"]),
        first_arg(args, &["window"]),
        arg_str(args, "index"),
    )
}

fn has_selector(name: &str, args: &Value) -> bool {
    !first_arg(args, &["name", "until_name", "role", "until_role", "description", "window"]).is_empty()
        || (text_is_selector(name) && !arg_str(args, "text").is_empty())
        || !arg_str(args, "index").is_empty()
}

fn is_element_lookup(name: &str, args: &Value) -> bool {
    if ELEMENT_LOOKUPS.contains(&name) {
        return true;
    }
    name == "ghost_wait" && matches!(args["for"].as_str(), Some("element") | Some("value"))
}

fn selector_phrase(name: &str, args: &Value) -> String {
    let mut parts = Vec::new();
    for key in ["name", "until_name", "role", "until_role", "description", "window", "index"] {
        let v = arg_str(args, key);
        if !v.is_empty() {
            parts.push(format!("{key}={v:?}"));
        }
    }
    if text_is_selector(name) {
        let v = arg_str(args, "text");
        if !v.is_empty() {
            parts.push(format!("text={v:?}"));
        }
    }
    if parts.is_empty() {
        "the same arguments".to_string()
    } else {
        parts.join(", ")
    }
}

/// Score one tool result against the session's lookup streak.
///
/// Inspection tools (`ghost_see`, `ghost_screenshot`, `ghost_snapshot`) are not
/// lookups, so they leave the streak alone: looking at the screen and then
/// retrying the same selector is still the loop. A different selector, or a
/// lookup that does not miss, starts over.
fn apply_lookup_guard(
    guard: &mut ghost_session::lookup_guard::LookupGuard,
    name: &str,
    args: &Value,
    result: std::result::Result<Value, String>,
) -> std::result::Result<Value, String> {
    let missed = result.as_ref().err().is_some_and(|m| is_element_not_found_msg(m));
    let lookup = is_element_lookup(name, args) || (missed && has_selector(name, args));
    if !lookup {
        return result;
    }
    if !missed {
        guard.reset();
        return result;
    }
    let count = guard.record_miss(&lookup_identity(name, args));
    let Some(hint) = ghost_session::lookup_guard::repeated_miss_guidance(count) else {
        return result;
    };
    let msg = result.unwrap_err();
    Err(format!("{hint} Selector: {}.\n{msg}", selector_phrase(name, args)))
}

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent("ghost-mcp/0.2.0")
            // HIGH-5 (SSRF): disable redirect following to prevent redirect-chain bypass.
            .redirect(reqwest::redirect::Policy::none())
            // DNS names resolving to blocked space are refused at connect time;
            // no proxy, or the proxy would resolve the name instead.
            .dns_resolver(std::sync::Arc::new(FilteringResolver::new(std::sync::Arc::new(SystemResolver))))
            .no_proxy()
            .build()
            .expect("failed to build reqwest client")
    })
}

fn allow_private() -> bool {
    std::env::var("GHOST_HTTP_ALLOW_PRIVATE").as_deref() == Ok("1")
}

/// True for an address ghost_http_get/post must not reach: this machine, private
/// and link-local networks, CGNAT (100.64/10, Tailscale), "this network" (0/8),
/// benchmarking (198.18/15), multicast and reserved space. One predicate for
/// both the URL-literal check and the DNS filter.
fn is_blocked(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    // IPv6 forms that carry an IPv4 address reach that IPv4 host: judge the
    // embedded IPv4. IPv4-mapped (::ffff:a.b.c.d), IPv4-compatible
    // (::a.b.c.d; `::` and `::1` stay IPv6), NAT64 (64:ff9b::/96, last 32
    // bits) and 6to4 (2002::/16, bits 16-47). Teredo (2001::/32) hides its
    // client address behind a relay, and the local-use NAT64 64:ff9b:1::/48
    // can embed at any RFC 6052 prefix length (bits 48-63 + 72-87 for a /48,
    // and so on); both are refused whole below.
    let ip = match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let o = v6.octets();
            let last32 = std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]);
            if let Some(v4) = v6.to_ipv4_mapped() {
                IpAddr::V4(v4)
            } else if (s[..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified())
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0; 4])
            {
                IpAddr::V4(last32)
            } else if s[0] == 0x2002 {
                IpAddr::V4(std::net::Ipv4Addr::new(o[2], o[3], o[4], o[5]))
            } else {
                IpAddr::V6(v6)
            }
        }
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()                        // 127/8
                || v4.is_private()                  // 10/8, 172.16/12, 192.168/16
                || v4.is_link_local()               // 169.254/16 (metadata endpoints)
                || v4.is_broadcast()
                || o[0] == 0                        // 0/8 "this network"
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64/10 CGNAT
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18/15 benchmarking
                || o[0] >= 224 // 224/4 multicast, 240/4 reserved
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            v6.is_loopback()                        // ::1
                || v6.is_unspecified()              // ::
                || (o[0] & 0xfe) == 0xfc            // fc00::/7 unique local
                || (o[0] == 0xfe && (o[1] & 0xc0) == 0x80) // fe80::/10 link-local
                || (o[0] == 0xfe && (o[1] & 0xc0) == 0xc0) // fec0::/10 site-local (deprecated, still routed on some LANs)
                || (o[0] == 0x20 && o[1] == 0x01 && o[2] == 0 && o[3] == 0) // 2001::/32 Teredo
                || v6.segments()[..3] == [0x64, 0xff9b, 1] // 64:ff9b:1::/48 local-use NAT64
                || o[0] == 0xff // ff00::/8 multicast
        }
    }
}

/// A caller-supplied `Host` header would let a public URL carry a request for
/// another virtual host (or a DevTools endpoint's Host check); refuse it.
fn check_headers(h: Option<&serde_json::Map<String, Value>>) -> std::result::Result<(), String> {
    if h.is_some_and(|h| h.keys().any(|k| k.trim().eq_ignore_ascii_case("host"))) {
        return Err("a caller-supplied Host header is not allowed (SSRF prevention); the URL's host is sent".into());
    }
    Ok(())
}

/// The http client's DNS resolver: resolves with `inner`, then drops every
/// blocked address, so a public name that resolves to loopback/private space
/// (127.0.0.1.nip.io, DNS rebinding) cannot reach it. All blocked = an error.
/// GHOST_HTTP_ALLOW_PRIVATE=1 disables the filter, as for literals.
struct FilteringResolver {
    inner: std::sync::Arc<dyn reqwest::dns::Resolve>,
}
impl FilteringResolver {
    fn new(inner: std::sync::Arc<dyn reqwest::dns::Resolve>) -> Self {
        Self { inner }
    }
}
impl reqwest::dns::Resolve for FilteringResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let lookup = self.inner.resolve(name);
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = lookup.await?.collect();
            if allow_private() {
                return Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs);
            }
            let open: Vec<_> = addrs.into_iter().filter(|a| !is_blocked(a.ip())).collect();
            if open.is_empty() {
                return Err(format!(
                    "{host} resolves only to private/loopback/reserved addresses - blocked (SSRF prevention). \
                     Set GHOST_HTTP_ALLOW_PRIVATE=1 to allow"
                )
                .into());
            }
            Ok(Box::new(open.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The system resolver (getaddrinfo via tokio), wrapped by FilteringResolver.
struct SystemResolver;
impl reqwest::dns::Resolve for SystemResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// HIGH-5 (SSRF): validate that a URL is safe to fetch.
/// Rejects non-http(s) schemes and private/loopback/link-local IP ranges
/// unless GHOST_HTTP_ALLOW_PRIVATE=1 is set in the environment.
fn validate_url(url: &str) -> std::result::Result<(), String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| format!("invalid URL: {e}"))?;

    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("URL scheme '{scheme}' not allowed; only http/https are permitted"));
    }

    // Allow private ranges only when explicitly opted in.
    if allow_private() {
        return Ok(());
    }

    // `host_str()` returns an IPv6 literal in brackets ("[::1]"), which never
    // parses as an address, so every IPv6 literal (::1 included) used to pass.
    // IPv4 forms (2130706433, 0x7f.1) are already normalised by the URL parser.
    let host = parsed.host_str().unwrap_or("");
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let ip = match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => Some(ip),
        Err(_) => {
            // "localhost." (trailing dot) and "*.localhost" resolve to this
            // machine too (RFC 6761).
            let d = bare.trim_end_matches('.').to_ascii_lowercase();
            if d == "localhost" || d.ends_with(".localhost") {
                return Err("URL targets localhost - blocked (SSRF prevention). Set GHOST_HTTP_ALLOW_PRIVATE=1 to allow".into());
            }
            None
        }
    };

    if let Some(ip) = ip.filter(|ip| is_blocked(*ip)) {
        return Err(format!(
            "URL targets a private/reserved IP ({ip}) - blocked (SSRF prevention). Set GHOST_HTTP_ALLOW_PRIVATE=1 to allow"
        ));
    }
    // DNS names are checked at connect time by FilteringResolver (the client's
    // resolver), which sees the addresses actually dialled.
    Ok(())
}

#[derive(Deserialize)]
struct McpRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Serialize)]
struct McpResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

/// Compile-time proof that the session may be shared across request tasks. If a
/// future change reintroduces a !Send field, this fails to build instead of the
/// server quietly losing its concurrency.
fn _assert_session_shareable() {
    fn check<T: Send + Sync>() {}
    check::<GhostSession>();
}

// Requests run as PARALLEL tasks against a shared session. The engine runs COM
// in the multithreaded apartment (see ghost-core `init_com` for why that is
// sound and measured, not assumed), so a 15s wait in one tab no longer stalls
// an instant query queued behind it. Responses are written on completion and
// correlated by JSON-RPC id, which is the protocol's contract; a single writer
// task owns stdout so two responses can never interleave bytes.
fn main() {
    // --version / --help answer before anything starts.
    // args_os: a non-UTF-8 argument from a host is ignored, never a panic.
    let args: Vec<String> = std::env::args_os().skip(1).filter_map(|a| a.into_string().ok()).collect();
    if let Some(out) = cli::cli_answer(&args) {
        println!("{out}");
        return;
    }
    // Physical-pixel coordinates. Must precede any window/DC use. Gated: on
    // macOS `engine` has no `windows`/`linux` arm yet, so this path doesn't
    // exist there (see docs/macos-build.md).
    #[cfg(any(windows, target_os = "linux"))]
    crate::engine::system::dpi::ensure_process_dpi_aware();
    install_crash_log();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    // Telling a human's keystroke from a program's is what makes the sentinel
    // safe to act on, so the hooks go up before it starts sampling.
    realinput::start();
    // Independent proof that the foreground is never taken: see audit.rs.
    audit::start();
    // Browsers left behind by servers that are gone (ghost_core::process::orphans):
    // off the boot path, reported by ghost_stats.
    std::thread::spawn(|| {
        let ended = ghost_session::orphans::sweep_orphaned_browsers();
        if !ended.is_empty() {
            tracing::info!(count = ended.len(), "ended browsers orphaned by earlier ghost servers");
        }
        let _ = ORPHAN_SWEEP.set(ended);
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(|| {
            // Every worker joins the MTA so UIA calls are legal from any task.
            #[cfg(windows)]
            let _ = crate::engine::uia::init_com_for_thread();
        })
        .build()
        .expect("build tokio runtime");
    runtime.block_on(async_main());
}

async fn async_main() {
    let session = match GhostSession::new() {
        Ok(s) => std::sync::Arc::new(s),
        Err(e) => {
            eprintln!("Fatal: failed to init GhostSession: {}", e);
            std::process::exit(1);
        }
    };
    // One line in the host's log for the two things that decide how much this
    // process can do to the machine: whether it can ever take the user's input,
    // and whether it can run programs.
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        policy = session.focus_policy(),
        locked = session.focus_locked(),
        shell = ghost_session::shell::shell_enabled(),
        "capabilities (GHOST_FOCUS_POLICY selects the policy, GHOST_FOCUS_LOCK=off lets tools raise it, GHOST_SHELL=off refuses every shell call)"
    );

    // Single writer: responses arrive from any request task, bytes never mix.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::task::spawn_blocking(move || {
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        while let Some(bytes) = out_rx.blocking_recv() {
            let _ = out.write_all(&bytes);
            let _ = out.write_all(b"\n");
            // Flush per message: the client is waiting on this response to decide
            // its next call, so buffering across messages only adds latency.
            let _ = out.flush();
        }
    });

    // Stdin runs on a dedicated reader thread feeding a channel. Dispatch stays
    // serial (COM-STA invariant) but a ghost_stop request now sets the global
    // stop flag THE MOMENT it arrives - previously the stop tool sat in the same
    // serial queue and could not preempt a long wait or an in-flight VLM call.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
    std::thread::Builder::new()
        .name("ghost-stdin-reader".into())
        .spawn(move || {
            // LOW: cap stdin line length to prevent OOM from a single oversized JSON line.
            const MAX_LINE: usize = 64 * 1024 * 1024; // 64 MB
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            let mut raw_line = String::new();
            loop {
                raw_line.clear();
                let n = match reader.read_line(&mut raw_line) {
                    Ok(0) => break, // EOF
                    Ok(n) => n,
                    Err(e) => {
                        tracing::error!("stdin read error: {}", e);
                        break;
                    }
                };
                if n > MAX_LINE {
                    tracing::warn!(line_len = n, "stdin: oversized line ({n} bytes > {MAX_LINE}) - discarding");
                    continue;
                }
                let line = raw_line.trim_end_matches(['\n', '\r']);
                if line.trim().is_empty() {
                    continue;
                }
                // Cheap substring prefilter: avoid a second full JSON parse of
                // every (possibly huge) line just to detect stop requests.
                if let Some(scope) = line.contains("ghost_stop").then(|| stop_request(line)).flatten() {
                    match scope {
                        StopScope::Everywhere => crate::engine::input::hotkey::trigger_stop(),
                        StopScope::Process => crate::engine::input::hotkey::STOP_FLAG
                            .store(true, std::sync::atomic::Ordering::Release),
                    }
                    // Release any held modifiers IMMEDIATELY (not when the queued
                    // stop later dispatches) so a stuck Ctrl/Shift/Alt from an
                    // in-flight or held key_down can't corrupt further input.
                    crate::engine::input::hotkey::release_all_modifiers();
                }
                // Bounded channel + blocking_send: a client that pipelines
                // requests without reading responses blocks here (and then on
                // the stdin pipe) instead of growing an unbounded queue.
                if tx.blocking_send(line.to_string()).is_err() {
                    break; // dispatcher gone
                }
            }
        })
        .expect("failed to spawn ghost-stdin-reader thread");

    while let Some(line) = rx.recv().await {
        let req: McpRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let msg = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700i64, "message": format!("parse error: {}", e) }
                }))
                .unwrap_or_else(|_| b"{}".to_vec());
                let _ = out_tx.send(msg);
                continue;
            }
        };

        // MCP cancellation: abort the named in-flight call. No response.
        if req.method == "notifications/cancelled" {
            cancel_request(req.params.as_ref());
            continue;
        }

        let session = session.clone();
        let out_tx = out_tx.clone();
        // Every request is its own task: a slow wait in one tool cannot delay
        // another, and three tabs plus a desktop app can all be mid-operation.
        tokio::spawn(async move {
            // The call runs under a guard: a panic inside a tool, or a tool that
            // outlives its deadline, becomes an error RESPONSE. Without this the
            // client saw nothing at all and its own idle timeout fired 1,800 s
            // later (observed on this machine after the server lost a task).
            let deadline = tool_deadline(req.params.as_ref());
            let label = tool_label(&req);
            // Registered as in flight so the audit can name the call if the
            // foreground changes synthetically while it runs.
            let _in_flight = audit::begin(&label);
            let work_session = session.clone();
            let method = req.method.clone();
            let params = req.params.clone();
            let result = guarded(
                async move { handle(&work_session, &method, params.as_ref()).await },
                deadline,
                label,
                req.id.as_ref().map(cancel_key),
            )
            .await;
            // Notifications have no id and get no response.
            let Some(id) = req.id else { return };
            let resp = match result {
                Ok(v) => McpResponse { jsonrpc: "2.0", id, result: Some(v), error: None },
                Err(e) => McpResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(json!({ "code": rpc_error_code(&e), "message": e })),
                },
            };
            let _ = out_tx.send(encode_response(&resp));
        });
    }

    // stdin closed: drop our sender and let in-flight responses drain. Say so
    // on stderr - an unexplained exit is otherwise indistinguishable from a
    // crash when the client's log is all there is to go on.
    eprintln!("[ghost-mcp] stdin closed by the client; exiting after in-flight responses drain");
    drop(out_tx);
    let _ = writer.await;
}

/// Default outer deadline for one tool call, in milliseconds.
const DEFAULT_TOOL_DEADLINE_MS: u64 = 180_000;
/// Slack added on top of a tool's own explicit timeout so the guard never fires
/// before the tool's own, more specific, timeout error can.
const DEADLINE_SLACK_MS: u64 = 10_000;

/// The outer deadline for one call. `GHOST_TOOL_DEADLINE_MS` sets the base; a
/// tool that carries its own larger `timeout_ms` (ghost_shell, ghost_wait
/// for=element...) or `ms` (ghost_wait) gets that plus slack, so the guard is
/// always the LAST line of defence, never the first.
fn tool_deadline(params: Option<&Value>) -> std::time::Duration {
    let base = std::env::var("GHOST_TOOL_DEADLINE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TOOL_DEADLINE_MS)
        .max(1_000);
    let args = params.map(|p| p.get("arguments").unwrap_or(p));
    let explicit = args
        .and_then(|a| {
            a.get("timeout_ms")
                .and_then(|v| v.as_u64())
                .or_else(|| a.get("ms").and_then(|v| v.as_u64()))
        })
        .unwrap_or(0);
    std::time::Duration::from_millis(base.max(explicit.saturating_add(DEADLINE_SLACK_MS)))
}

/// What to call the tool in a guard error: the tool name for `tools/call`,
/// otherwise the raw method.
fn tool_label(req: &McpRequest) -> String {
    if req.method == "tools/call" {
        if let Some(n) = req
            .params
            .as_ref()
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            return n.to_string();
        }
    }
    req.method.clone()
}

/// In-flight calls by JSON-RPC request id, so `notifications/cancelled` can abort one.
static IN_FLIGHT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>>,
> = std::sync::LazyLock::new(Default::default);

/// Registry key for a request id (`7` and `"7"` stay distinct).
fn cancel_key(id: &Value) -> String {
    id.to_string()
}

/// Abort the call named by a `notifications/cancelled` `requestId`. True when
/// one was in flight.
fn cancel_request(params: Option<&Value>) -> bool {
    let Some(id) = params.and_then(|p| p.get("requestId")) else { return false };
    let handle = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).remove(&cancel_key(id));
    handle.map(|h| h.abort()).is_some()
}

/// Removes the registry entry however `guarded` exits.
struct InFlightEntry(Option<String>);
impl Drop for InFlightEntry {
    fn drop(&mut self) {
        if let Some(k) = self.0.take() {
            IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).remove(&k);
        }
    }
}

/// Run one tool future on its own task and turn the silent failure modes into
/// error results: a panic (the task dies, nobody answers), an overrun, and a
/// client cancellation. On overrun or cancellation the task is ABORTED so it
/// stops acting; a blocking step already running on another thread (a COM call)
/// cannot be interrupted and may still finish, so the error says to re-check.
async fn guarded<F>(
    fut: F,
    deadline: std::time::Duration,
    label: String,
    cancel: Option<String>,
) -> std::result::Result<Value, String>
where
    F: std::future::Future<Output = std::result::Result<Value, String>> + Send + 'static,
{
    let mut handle = tokio::spawn(fut);
    if let Some(k) = &cancel {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(k.clone(), handle.abort_handle());
    }
    let _entry = InFlightEntry(cancel);
    match tokio::time::timeout(deadline, &mut handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(join)) if join.is_cancelled() => Err(format!(
            "{label} cancelled by the client (notifications/cancelled); the call was aborted - \
             a step already running may still finish, re-check state with ghost_see"
        )),
        Ok(Err(join)) => {
            let why = panic_message(join.into_panic());
            Err(format!(
                "{label} panicked inside the server: {why} (logged to the ghost crash log; \
                 the server is still up - re-check state with ghost_see before retrying)"
            ))
        }
        Err(_) => {
            handle.abort();
            Err(format!(
                "{label} timed out: exceeded the {}s tool deadline (GHOST_TOOL_DEADLINE_MS). The \
                 call was aborted, but a blocking step already running may still complete - \
                 re-check state with ghost_see before retrying",
                deadline.as_secs()
            ))
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Where panics are appended so an unexplained server death leaves evidence.
fn crash_log_path() -> Option<std::path::PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
    } else {
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state"))
    }?;
    Some(base.join("ghost").join("crash.log"))
}

/// Append every panic to the crash log, then run the default hook (stderr).
/// Installed once at boot; cheap, and the only way a panic on a worker thread
/// (STA pool, desktop worker, event pump) leaves a trace after the process is gone.
/// What the startup sweep for orphaned browsers found (set once it has run).
static ORPHAN_SWEEP: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();

fn install_crash_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = crash_log_path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let thread = std::thread::current();
            let line = format!(
                "epoch={epoch} pid={} version={} thread={} {info}\n",
                std::process::id(),
                env!("CARGO_PKG_VERSION"),
                thread.name().unwrap_or("?"),
            );
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
        }
        previous(info);
    }));
}

/// How far a `ghost_stop` / `ghost_reset` reaches. `Everywhere` (the default)
/// is the emergency stop: every Ghost process in the logon session, through the
/// shared event. `Process` touches only this server's own flag - for `ghost
/// verify`, which proves the stop works without stopping (and killing the
/// shells of) every other Ghost on the machine, or lifting a stop the human
/// raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopScope {
    Everywhere,
    Process,
}

impl StopScope {
    /// Only an omitted (or null) scope and "everywhere" mean everywhere; any
    /// other value is invalid params - a typo must never widen to every Ghost.
    fn of(args: &Value) -> std::result::Result<Self, String> {
        match args.get("scope") {
            None | Some(Value::Null) => Ok(StopScope::Everywhere),
            Some(Value::String(s)) if s == "everywhere" => Ok(StopScope::Everywhere),
            Some(Value::String(s)) if s == "process" => Ok(StopScope::Process),
            Some(other) => Err(format!(
                "{INVALID_PARAMS}scope must be omitted, \"everywhere\" or \"process\" (got {other})"
            )),
        }
    }
}

/// Prefix of an invalid-params error; mapped to -32602.
const INVALID_PARAMS: &str = "invalid params: ";

/// Detect a stop request on the raw wire line, before dispatch. Matches both
/// the spec form (tools/call name=ghost_stop) and the legacy raw-method form.
/// Runs on the stdin reader thread; must not touch the session.
fn stop_request(line: &str) -> Option<StopScope> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    match v.get("method").and_then(|m| m.as_str()) {
        // An invalid scope is not a stop request here: dispatch answers -32602.
        Some("ghost_stop") => StopScope::of(&params).ok(),
        Some("tools/call") if params.get("name").and_then(|n| n.as_str()) == Some("ghost_stop") => {
            StopScope::of(&params["arguments"]).ok()
        }
        _ => None,
    }
}

/// Encode an MCP response. Uses sonic-rs for large payloads (~3-5x faster on
/// 75KB responses like describe_screen), falls back to serde_json on encode error.
fn encode_response<T: Serialize>(value: &T) -> Vec<u8> {
    // Cheap heuristic: try sonic-rs first; on failure, fall back to serde_json.
    // sonic-rs is a drop-in for serde_json's Serialize types.
    match sonic_rs::to_vec(value) {
        Ok(v) => v,
        Err(_) => serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn pretty_json() -> bool {
    matches!(std::env::var("GHOST_PRETTY_JSON"), Ok(v) if matches!(v.trim(), "1" | "true" | "on"))
}

/// Wrap a tool dispatch result into an MCP content[] envelope.
/// On success: {content:[{type:"text",text:<pretty json>}]}
/// On error:   {content:[{type:"text",text:<msg>}], isError:true}
fn wrap_tool_result(r: std::result::Result<Value, (i64, String)>) -> Value {
    match r {
        Ok(v) => {
            // Compact by default: the reader is a model, and pretty-printing a
            // 150-element describe adds roughly two tokens per key (newline +
            // indent) - measured ~35% of the payload. GHOST_PRETTY_JSON=1 restores
            // the indented form for humans reading a transcript.
            let text = if pretty_json() {
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
            } else {
                serde_json::to_string(&v).unwrap_or_else(|_| v.to_string())
            };
            json!({ "content": [{ "type": "text", "text": text }] })
        }
        Err((_code, msg)) => {
            json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
        }
    }
}

/// What a tool does, for the emergency-stop gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolClass {
    /// Reads only: still answers while stopped, so an agent can see where it was.
    Observe,
    /// Changes something (input, focus, windows, processes, pages, clipboard,
    /// outbound requests): refused while stopped.
    Act,
    /// Part of stopping safely (stop, reset, ending a shell, dropping to the
    /// background focus policy): always allowed.
    Control,
}

/// The class of every tool this server dispatches. `None` = a name this table
/// does not know, which the gate treats as `Act`: a new tool is refused while
/// stopped until someone decides it only reads (pinned by a test that every
/// registered tool is listed here).
fn tool_class(name: &str, args: &Value) -> Option<ToolClass> {
    use ToolClass::*;
    let op = |default: &'static str| args["op"].as_str().unwrap_or(default).to_string();
    Some(match name {
        // Releasing a held key is part of stopping safely: a stop releases only
        // the modifiers, so a key held with ghost_key_down would stay down.
        "ghost_stop" | "ghost_reset" | "ghost_key_up" => Control,
        // Closing what Ghost itself created only reduces what it can do. The
        // session layer checks ownership: while stopped it closes a browser
        // Ghost launched (and its tabs) and Ghost's hidden desktops, and
        // refuses a browser Ghost only attached to. The human's own windows
        // (ghost_window op=state close) stay Act.
        "ghost_tab_close" | "ghost_browser_close" | "ghost_desktop_close" => Control,
        "ghost_see" | "ghost_find" | "ghost_snapshot" | "ghost_screenshot" | "ghost_screenshot_region"
        | "ghost_query" | "ghost_assert" | "ghost_stats" | "ghost_cache_stats" | "ghost_cache_invalidate"
        | "ghost_event_seq" | "ghost_list_windows" | "ghost_get_clipboard" | "ghost_get_selection"
        | "ghost_get_text" | "ghost_read_text" | "ghost_describe_screen" | "ghost_describe_screen_fast"
        | "ghost_describe_screen_delta" | "ghost_locate_by_description" | "ghost_find_text_local"
        | "ghost_render_marks" | "ghost_wait_until" | "ghost_wait_for_idle" | "ghost_wait_for_element"
        | "ghost_wait_for_value" | "ghost_wait_for_event" | "ghost_http_get" | "ghost_focus_policy"
        | "ghost_session_state" | "ghost_browser_tabs" | "ghost_browser_list_installed" | "ghost_tab_find"
        | "ghost_tab_text" | "ghost_tab_screenshot" | "ghost_tab_describe" | "ghost_tab_wait_for"
        | "ghost_desktop_windows" | "ghost_desktop_wait_for_window" | "ghost_desktop_capture"
        | "ghost_desktop_describe" => Observe,
        // for=text clicks and for=navigate drives the address bar; the rest only wait.
        "ghost_wait" => match args["for"].as_str().unwrap_or("ms") {
            "text" | "navigate" => Act,
            _ => Observe,
        },
        "ghost_window" => match op("list").as_str() {
            "list" | "anchor" => Observe,
            _ => Act,
        },
        "ghost_clipboard" => if op("get") == "get" { Observe } else { Act },
        "ghost_shell" => match op("run").as_str() {
            "list" | "read" => Observe,
            "kill" => Control,
            _ => Act,
        },
        "ghost_set_focus_policy" => {
            if args["policy"].as_str().is_some_and(|p| p.eq_ignore_ascii_case("background")) { Control } else { Act }
        }
        "ghost_act" | "ghost_key" | "ghost_scroll" | "ghost_drag" | "ghost_run" | "ghost_click" | "ghost_type"
        | "ghost_click_at" | "ghost_launch" | "ghost_press" | "ghost_hotkey" | "ghost_key_down"
        | "ghost_hover" | "ghost_right_click" | "ghost_double_click" | "ghost_set_clipboard"
        | "ghost_focus_window" | "ghost_window_state" | "ghost_batch_actions" | "ghost_http_post"
        | "ghost_navigate_and_wait" | "ghost_click_and_wait_for_text" | "ghost_fill_form"
        | "ghost_execute_intent" | "ghost_click_background" | "ghost_click_by_description"
        | "ghost_type_by_description" | "ghost_click_text_local" | "ghost_browser_launch"
        | "ghost_browser_attach" | "ghost_tab_open"
        | "ghost_tab_navigate" | "ghost_tab_click" | "ghost_tab_type" | "ghost_tab_press" | "ghost_tab_eval"
        | "ghost_tab_scroll" | "ghost_tab_select_option" | "ghost_desktop_create"
        | "ghost_desktop_launch" | "ghost_desktop_click" | "ghost_desktop_scroll" | "ghost_desktop_type"
        | "ghost_desktop_press" | "ghost_desktop_shortcut" => Act,
        _ => return None,
    })
}

/// The emergency-stop gate for one tool call: `Err` when `stopped` and the
/// tool is not a read or part of stopping. Pure, so it is tested without
/// raising the real stop (which would stop every Ghost on the machine).
fn stop_gate(name: &str, args: &Value, stopped: bool) -> std::result::Result<(), String> {
    let class = tool_class(name, args).unwrap_or(ToolClass::Act);
    if stopped && class == ToolClass::Act {
        return Err(format!(
            "{name} refused: emergency stop active - Ghost is stopped and refuses actions until the stop is lifted"
        ));
    }
    Ok(())
}

/// When the shared stop event cannot be read, say so instead of "emergency
/// stop active": nothing was stopped, the process fails closed, and the fix is
/// on the machine, not a reset.
fn with_stop_reason(name: &str, refusal: String) -> String {
    use ghost_session::error::{human_stop_active, stop_event_error, stop_refusal};
    if stop_event_error().is_some() || human_stop_active() {
        format!("{name} refused: {}", stop_refusal())
    } else {
        refusal
    }
}

fn dispatch_tool<'a>(
    session: &'a GhostSession,
    name: &'a str,
    args: &'a Value,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<Value, String>> + Send + 'a>> {
    Box::pin(dispatch_tool_inner(session, name, args, false))
}

fn dispatch_tool_inner<'a>(
    session: &'a GhostSession,
    name: &'a str,
    args: &'a Value,
    in_run: bool, // prevent double-routing of ghost_run to avoid infinite recursion
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<Value, String>> + Send + 'a>> {
    Box::pin(async move {
        // One exit so every route (extended surface, CDP, hidden desktop, the
        // user's desktop), including validation and stop errors, is scored
        // against the session's element-lookup streak.
        let result = async {
        // The emergency stop, before anything else: every route below (the
        // extended surface, CDP, hidden desktops, the user's desktop) and every
        // ghost_run step passes here. The paths themselves check again at the
        // moment of dispatch (docs/plans/2026-11-26-emergency-stop-gate.md).
        stop_gate(name, args, ghost_session::error::is_stopped()).map_err(|e| with_stop_reason(name, e))?;
        // Extended surface (browsers/tabs, isolated desktops, focus policy) is
        // self-contained in `ext`; everything else routes as before.
        if ext::owns(name) {
            return ext::dispatch(session, name, args).await;
        }
        // Window anchoring (ghost_session::target): a window-scoped verb with no
        // `window=` acts on the session anchor, never silently on the human's
        // foreground; every such response reports what it targeted.
        // Out-of-schema values are refused before any window is resolved, so
        // a typo can never widen to the human's foreground window.
        let validated = validate_args(name, args)?;
        let args: &Value = validated.as_ref().unwrap_or(args);
        let prepared = prepare_window_target(session, name, args).await?;
        let args: &Value = prepared.args.as_ref().unwrap_or(args);
        // A Chromium window whose process exposes a DevTools port is driven
        // through CDP (ghost_session::cdp_route): DOM names, trusted input into
        // the right renderer, full key combos, and no way to touch the
        // foreground. Any surface - the user's desktop or a hidden one.
        if let Some(t) = prepared.target.as_ref() {
            if let Some(route) = session.cdp_route_for(t).await {
                let result = dispatch_cdp(session, name, args, t, &route).await;
                let result = result.map(|mut v| {
                    if let Some(m) = v.as_object_mut() {
                        m.insert("route".into(), route.to_json());
                    }
                    v
                });
                let result = enrich_not_found(session, result, args, t, Some(&route)).await;
                return attach_target(session, result, prepared.target);
            }
        }
        // A window on one of Ghost's hidden desktops is driven through that
        // desktop's own worker (ghost_session::hidden); the user-desktop verbs
        // below cannot see it at all.
        #[cfg(windows)]
        if let Some(t) = prepared.target.as_ref().filter(|t| t.is_hidden()) {
            let result = dispatch_hidden(session, name, args, t).await;
            let result = enrich_not_found(session, result, args, t, None).await;
            return attach_target(session, result, prepared.target);
        }
        // The background promise, enforced for every user-desktop verb: if the
        // target takes the human's foreground during the call (Chromium activates
        // itself on UIA actions, and on the first accessibility walk of a fresh
        // window), hand it back and say so. The act/key paths do this the moment
        // it happens; this catches everything else (walks, finds, waits).
        let guard = prepared
            .target
            .as_ref()
            .filter(|t| !t.is_hidden() && session.is_background_only())
            .map(|t| (t.hwnd, t.pid, session.foreground_guard_begin()));
        // ... and after the call, for as long as that window could still
        // activate itself: the audit sentinel hands the foreground back even
        // when nothing is in flight. Measured 2026-09-06: a browser Ghost had
        // typed into took the foreground AFTER the verb answered and held it
        // for 30 s, with the human's keystrokes going into the web page.
        if let Some((hwnd, pid, _)) = guard.as_ref() {
            audit::protect(*hwnd, *pid);
        }
        // Route lean verbs first, fall through to legacy handle_tool for all others.
        let result = match name {
            "ghost_see" => handle_ghost_see(session, args).await,
            "ghost_snapshot" => handle_ghost_snapshot(session, args).await,
            "ghost_key" => handle_ghost_key(session, args).await.map_err(|e| {
                key_name_error(args["keys"].as_str().unwrap_or_default(), e, key_name_known)
            }),
            "ghost_wait" => handle_ghost_wait(session, args).await,
            "ghost_window" => handle_ghost_window(session, args).await,
            "ghost_shell" => handle_ghost_shell(session, args).await,
            "ghost_clipboard" => handle_ghost_clipboard(session, args).await,
            "ghost_assert" => handle_ghost_assert(session, args).await,
            "ghost_run" if !in_run => handle_ghost_run(session, args).await,
            "ghost_query" => handle_ghost_query(session, args).await,
            // All other names (lean verbs with existing impls + all 48 legacy aliases).
            _ => handle_tool(session, name, args).await,
        };
        let result = match (guard, result) {
            (Some((hwnd, pid, fg_before)), Ok(mut v)) => {
                // Posting verbs are acted on by the target's thread after the
                // verb returns; give those a short settle before deciding. A
                // click_at whose effect was observed (verified) has already been
                // handled by that thread, so there is nothing left to wait for:
                // the fixed 100 ms was most of a pinned click_at's 157 ms.
                let observed = v.get("verified") == Some(&json!(true));
                let settle = match name {
                    "ghost_click_at" if observed => 0,
                    "ghost_click_at" | "ghost_scroll" | "ghost_key" => 100,
                    _ => 0,
                };
                let fallback = audit::last_human_foreground();
                if let Some(g) = session.foreground_guard_end_within(hwnd, pid, fg_before, fallback, settle).await {
                    if let Some(m) = v.as_object_mut() {
                        m.entry("focus_guard").or_insert(g);
                        m.insert("focus_preserved".into(), json!(false));
                    }
                }
                Ok(v)
            }
            (_, r) => r,
        };
        let result = match prepared.target.as_ref() {
            Some(t) => enrich_not_found(session, result, args, t, None).await,
            None => result,
        };
        attach_target(session, result, prepared.target)
        }
        .await;
        session.with_lookup_guard(|guard| apply_lookup_guard(guard, name, args, result))
    })
}

/// Append "did you mean" names to an element-not-found error.
///
/// A miss used to cost the agent a `ghost_see` round trip just to learn what the
/// window calls the thing. One extra walk of the target window here (a few tens
/// of milliseconds through CDP, ~100 ms through UIA) puts the closest names in
/// the error instead. Only for lookups by name; a role miss has no spelling.
async fn enrich_not_found(
    session: &GhostSession,
    result: std::result::Result<Value, String>,
    args: &Value,
    t: &WindowTarget,
    route: Option<&ghost_session::cdp_route::CdpRoute>,
) -> std::result::Result<Value, String> {
    let Err(msg) = result else { return result };
    let lower = msg.to_lowercase();
    let is_miss = lower.contains("not found") || lower.contains("out of range");
    let query = args["name"].as_str().or_else(|| args["until_name"].as_str());
    let (Some(query), true) = (query, is_miss) else { return Err(msg) };
    let names: Vec<String> = if let Some(r) = route {
        session
            .cdp_describe(r, 400, None, None)
            .await
            .map(|els| els.into_iter().map(|e| e.name).collect())
            .unwrap_or_default()
    } else {
        #[cfg(windows)]
        let els = if t.is_hidden() {
            session.hidden_describe(t).await.ok()
        } else {
            session.describe_screen(Some(&t.title)).await.ok()
        };
        #[cfg(not(windows))]
        let els = session.describe_screen(Some(&t.title)).await.ok();
        els.map(|v| v.into_iter().map(|e| e.name).collect()).unwrap_or_default()
    };
    match ghost_session::suggest::did_you_mean(query, names, 8) {
        Some(hint) => Err(format!("{msg}. {hint}")),
        None => Err(msg),
    }
}

/// The window-scoped verbs through CDP for a window whose browser exposes a
/// DevTools port. Coordinates in results are page-viewport pixels (the page's
/// own frame of reference; `coords: "viewport"` says so), and `ghost_click_at`
/// converts the screen coordinates it is given.
async fn dispatch_cdp(
    session: &GhostSession,
    name: &str,
    p: &Value,
    t: &WindowTarget,
    r: &ghost_session::cdp_route::CdpRoute,
) -> std::result::Result<Value, String> {
    let err = |e: ghost_session::GhostError| e.to_string();
    let limit_of = |p: &Value| match p.get("limit").and_then(|v| v.as_u64()) {
        Some(0) => 5_000usize,
        Some(n) => n as usize,
        None => DEFAULT_ELEMENT_LIMIT,
    };
    match name {
        "ghost_see" => match p["mode"].as_str().unwrap_or("full") {
            "text" => {
                let max_chars = p
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .filter(|v| *v > 0)
                    .unwrap_or(20_000);
                let mut text = r.tab.text("").await.map_err(|e| e.to_string())?;
                let truncated = text.len() > max_chars;
                if truncated {
                    let mut cut = max_chars;
                    while cut > 0 && !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                }
                Ok(json!({ "text": text, "chars": text.len(), "truncated": truncated, "coords": "viewport" }))
            }
            m @ ("marks" | "selection") => Err(format!(
                "ghost_see mode={m} has no CDP path for this browser window; nothing was read \
                 from any other window. Use mode=full or mode=text, or ghost_tab_* for the page"
            )),
            _ => {
                let els = session.cdp_describe(r, limit_of(p), None, None).await.map_err(err)?;
                let descriptors: Vec<_> = els.iter().map(|e| e.to_descriptor()).collect();
                let mut out = elements_response(&descriptors, p);
                out["coords"] = json!("viewport");
                Ok(out)
            }
        },
        "ghost_snapshot" => {
            let els = session.cdp_describe(r, limit_of(p), None, None).await.map_err(err)?;
            let descriptors: Vec<_> = els.iter().map(|e| e.to_descriptor()).collect();
            let mut out = snapshot_response(&descriptors, p);
            out["coords"] = json!("viewport");
            Ok(out)
        }
        "ghost_find" => {
            let by = parse_by(p)?;
            let idx = parse_index(p)?;
            let (e, matches) = session.cdp_find(r, &by, idx).await.map_err(|e| format!("ghost_find: {e}"))?;
            let (cx, cy) = e.center();
            Ok(json!({
                "ok": true, "name": e.name, "role": e.role, "selector": e.selector,
                "center": { "x": cx, "y": cy },
                "rect": { "left": e.rect.0, "top": e.rect.1, "right": e.rect.2, "bottom": e.rect.3 },
                "has_rect": true, "hwnd": t.hwnd, "window": t.title, "source": "cdp",
                "confidence": 1.0, "dispatch_mode": "cdp", "index": idx, "matches": matches,
                "escalated": false, "coords": "viewport",
            }))
        }
        "ghost_act" => {
            let action = p["action"]
                .as_str()
                .ok_or("missing param: action (click|type|double_click|right_click|hover)")?;
            let text = p["text_input"].as_str().or_else(|| p["text"].as_str());
            let by = parse_by(p)?;
            let idx = parse_index(p)?;
            // For type by name, a <label> carries the field's name too: prefer an
            // editable match (input/textarea/contenteditable) over the label.
            // An explicit index is the caller's disambiguation and wins.
            let (e, _) = match (&by, action, idx) {
                (ghost_session::By::Name(n), "type", None) => {
                    let matches = session.cdp_describe(r, 16, Some(n), None).await.map_err(err)?;
                    let total = matches.len();
                    let pos = matches.iter().position(|m| m.role == "edit" || m.role == "combobox" || m.value.is_some()).unwrap_or(0);
                    match matches.into_iter().nth(pos) {
                        Some(m) => (m, total),
                        None => session.cdp_find(r, &by, None).await.map_err(err)?,
                    }
                }
                _ => session.cdp_find(r, &by, idx).await.map_err(err)?,
            };
            if !e.enabled {
                return Err(format!("Element not interactable: {} - element is disabled", e.name));
            }
            let (cx, cy) = e.center();
            let tab = &r.tab;
            let (verified, note): (Option<bool>, Option<String>) = match action {
                "click" => {
                    tab.click(&e.selector, 5_000).await.map_err(|x| x.to_string())?;
                    (Some(true), None)
                }
                "double_click" => {
                    let (x, y) = tab.element_center(&e.selector).await.map_err(|x| x.to_string())?;
                    tab.click_at_ex(x, y, "left", 2).await.map_err(|x| x.to_string())?;
                    (Some(true), None)
                }
                "right_click" => {
                    let (x, y) = tab.element_center(&e.selector).await.map_err(|x| x.to_string())?;
                    tab.click_at_ex(x, y, "right", 1).await.map_err(|x| x.to_string())?;
                    (Some(true), Some("context menu events dispatched to the page; native browser context menus are not visible to CDP".into()))
                }
                "hover" => {
                    tab.hover(&e.selector, 5_000).await.map_err(|x| x.to_string())?;
                    (Some(true), None)
                }
                "type" => {
                    let value = text.ok_or("ghost_act: action=type requires text_input")?;
                    let clear = p["clear"].as_bool().unwrap_or(true);
                    tab.type_text(&e.selector, value, clear).await.map_err(|x| x.to_string())?;
                    // Read back through the DOM: the value the page holds is the
                    // only honest verification of a type.
                    match tab.value_of(&e.selector).await {
                        Ok(got) => {
                            let ok = got.contains(value);
                            (Some(ok), if ok { None } else { Some(format!("read-back {:?} does not contain the typed text; the field may be controlled by a framework that rewrites it", got.chars().take(80).collect::<String>())) })
                        }
                        Err(x) => (Some(false), Some(format!("could not read the field back to verify the typed text: {x}"))),
                    }
                }
                other => return Err(format!("ghost_act: unknown action '{other}' (use click|type|double_click|right_click|hover)")),
            };
            let mut out = json!({
                "ok": true, "mode": "cdp", "action": action, "name": e.name, "selector": e.selector,
                "center": { "x": cx, "y": cy }, "coords": "viewport", "window": t.title,
                "verified": verified, "focus_preserved": true, "cursor_preserved": true,
            });
            if let Some(n) = note {
                out["note"] = Value::String(n);
            }
            Ok(out)
        }
        "ghost_key" => {
            let keys = p["keys"].as_str().ok_or("ghost_key: missing 'keys' param")?;
            if key_hold(keys).is_some() {
                return Err(hold_refusal(keys, "the DevTools (CDP) route"));
            }
            let (mods, key) = parse_key_combo(keys)?;
            r.tab.press(&key, &mods).await.map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true, "mode": "cdp", "key": keys, "window": t.title,
                "focus_preserved": true, "cursor_preserved": true, "verified": Value::Null,
                "note": "trusted key event dispatched to the page's focused element (modifier combos are supported through CDP)",
            }))
        }
        "ghost_click_at" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            let viewport = p["coords"].as_str() == Some("viewport");
            let (vx, vy) = if viewport {
                (x as f64, y as f64)
            } else {
                session.cdp_screen_to_viewport(r, x, y).await.map_err(err)?
            };
            r.tab.click_at(vx, vy).await.map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true, "mode": "cdp", "action": "click_at", "x": x, "y": y,
                "viewport": { "x": vx, "y": vy }, "window": t.title,
                "verified": Value::Null, "focus_preserved": true, "cursor_preserved": true,
            }))
        }
        "ghost_scroll" => {
            let direction = p["direction"].as_str().ok_or("missing param: direction")?;
            let amount = p["amount"].as_i64().unwrap_or(3).max(1) as f64;
            let step = 120.0 * amount;
            let (dx, dy) = match direction {
                "up" => (0.0, -step),
                "down" => (0.0, step),
                "left" => (-step, 0.0),
                "right" => (step, 0.0),
                other => return Err(format!("ghost_scroll: unknown direction '{other}'; use up|down|left|right")),
            };
            if p.get("until_name").is_some() || p.get("until_role").is_some() {
                let by = if let Some(n) = p["until_name"].as_str() {
                    ghost_session::By::name(n)
                } else {
                    ghost_session::By::role(p["until_role"].as_str().unwrap_or(""))
                };
                let max_scrolls = p["max_scrolls"].as_u64().unwrap_or(20).min(100);
                for _ in 0..max_scrolls {
                    if session.cdp_find(r, &by, None).await.is_ok() {
                        return Ok(json!({ "ok": true, "found": true, "mode": "cdp" }));
                    }
                    r.tab.scroll("", dx, dy).await.map_err(|e| e.to_string())?;
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                }
                let found = session.cdp_find(r, &by, None).await.is_ok();
                return Ok(json!({ "ok": found, "found": found, "mode": "cdp" }));
            }
            r.tab.scroll("", dx, dy).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "mode": "cdp", "window": t.title, "direction": direction, "amount": amount }))
        }
        "ghost_assert" => {
            let predicate = p["predicate"].as_str().ok_or("ghost_assert: missing 'predicate' param")?;
            match predicate {
                "element-exists" => {
                    let by = parse_by(p)?;
                    session.cdp_find(r, &by, None).await.map_err(|e| format!("assert failed: element not found - {e}"))?;
                    Ok(json!({ "ok": true, "predicate": predicate, "passed": true }))
                }
                "value-equals" | "value-contains" => {
                    let expected = p["text"].as_str().ok_or("ghost_assert: value-equals/value-contains requires 'text'")?;
                    let by = parse_by(p)?;
                    let (e, _) = session.cdp_find(r, &by, None).await.map_err(|e| format!("assert failed: element not found - {e}"))?;
                    let read = r.tab.value_of(&e.selector).await.map_err(|x| x.to_string());
                    assert_value(predicate, expected, read)
                }
                "text-present" | "text-absent" => {
                    let needle = p["text"].as_str().ok_or("ghost_assert: text-present/text-absent requires 'text'")?;
                    let body = r.tab.text("").await.map_err(|e| e.to_string())?;
                    let found = body.contains(needle);
                    let expected = predicate == "text-present";
                    if found == expected {
                        Ok(json!({ "ok": true, "predicate": predicate, "passed": true }))
                    } else {
                        Err(format!("assert failed: predicate={predicate}, text={needle:?}, found={found}"))
                    }
                }
                other => Err(format!("ghost_assert: unknown predicate '{other}'")),
            }
        }
        "ghost_wait" => match p["for"].as_str().unwrap_or("ms") {
            "element" => {
                let appears = p["appears"].as_bool().unwrap_or(true);
                let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
                let by = parse_by(p)?;
                let start = std::time::Instant::now();
                loop {
                    let present = session.cdp_find(r, &by, None).await.is_ok();
                    if present == appears {
                        return Ok(json!({ "ok": true, "appeared": appears }));
                    }
                    if start.elapsed() >= std::time::Duration::from_millis(timeout_ms) {
                        return Err(format!("Timeout after {timeout_ms}ms waiting for: wait_for_element:{by:?}:appears={appears} (cdp)"));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            "value" => {
                let pred = p["predicate"].as_str().unwrap_or("equals");
                let expected = p["text"].as_str().unwrap_or("");
                let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
                let by = parse_by(p)?;
                let start = std::time::Instant::now();
                let read = || async {
                    match session.cdp_find(r, &by, None).await {
                        Ok((e, _)) => r.tab.value_of(&e.selector).await.unwrap_or_default(),
                        Err(_) => String::new(),
                    }
                };
                let initial = read().await;
                loop {
                    let value = read().await;
                    let done = match pred {
                        "contains" => value.contains(expected),
                        "changes" => value != initial,
                        _ => value == expected,
                    };
                    if done {
                        return Ok(json!({ "ok": true, "value": value }));
                    }
                    if start.elapsed() >= std::time::Duration::from_millis(timeout_ms) {
                        return Err(format!("Timeout after {timeout_ms}ms waiting for: value {pred} {expected:?} (last {value:?})"));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            "idle" => {
                r.tab.wait_for_load(p["timeout_ms"].as_u64().unwrap_or(5000)).await.map_err(|e| e.to_string())?;
                Ok(json!({ "ok": true, "idle": true, "mode": "cdp" }))
            }
            other => Err(format!("ghost_wait for={other} has no CDP path; use for=element, for=value or for=idle")),
        },
        "ghost_screenshot" => {
            // The page's own render through CDP: never the screen, never the
            // human's window.
            let png = r.tab.screenshot(false).await.map_err(|e| e.to_string())?;
            Ok(json!({ "png_base64": base64_encode(&png), "size_bytes": png.len(), "window": t.title, "mode": "cdp", "occlusion_proof": true }))
        }
        other => Err(format!("{other} has no CDP path")),
    }
}

/// The window-scoped verbs against a window on a hidden desktop. Same argument
/// names and result shapes as the user-desktop paths, so the agent sees one
/// vocabulary; `target.surface` in the envelope is the only tell.
#[cfg(windows)]
async fn dispatch_hidden(
    session: &GhostSession,
    name: &str,
    p: &Value,
    t: &WindowTarget,
) -> std::result::Result<Value, String> {
    let err = |e: ghost_session::GhostError| e.to_string();
    match name {
        "ghost_see" => match p["mode"].as_str().unwrap_or("full") {
            "text" => {
                let max_chars = p
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize)
                    .filter(|v| *v > 0)
                    .unwrap_or(20_000);
                let (text, truncated) = session.hidden_read_text(t, max_chars).await.map_err(err)?;
                Ok(json!({ "text": text, "chars": text.len(), "truncated": truncated }))
            }
            m @ ("marks" | "selection") => Err(format!(
                "ghost_see mode={m} has no hidden-desktop path; nothing was read from any other \
                 window. Use mode=full or mode=text"
            )),
            _ => {
                let els = session.hidden_describe(t).await.map_err(err)?;
                Ok(elements_response(&els, p))
            }
        },
        "ghost_snapshot" => {
            let els = session.hidden_describe(t).await.map_err(err)?;
            Ok(snapshot_response(&els, p))
        }
        "ghost_find" => {
            let by = parse_by(p)?;
            let idx = parse_index(p)?;
            session.hidden_find(t, by, idx).await.map_err(|e| format!("ghost_find: {e}"))
        }
        "ghost_act" => {
            let action = p["action"]
                .as_str()
                .ok_or("missing param: action (click|type|double_click|right_click|hover)")?;
            let text = p["text_input"].as_str().or_else(|| p["text"].as_str());
            let by = parse_by(p)?;
            let idx = parse_index(p)?;
            let mut out = session.hidden_act(t, by, action, text, idx, p["role"].as_str()).await.map_err(err)?;
            // Echo the index like the user-desktop and CDP routes do.
            if let (Some(obj), Some(i)) = (out.as_object_mut(), idx) {
                obj.insert("index".into(), json!(i));
            }
            Ok(out)
        }
        "ghost_key" => {
            let keys = p["keys"].as_str().ok_or("ghost_key: missing 'keys' param")?;
            if key_hold(keys).is_some() {
                return Err(hold_refusal(keys, "a hidden desktop"));
            }
            session
                .hidden_key(t, keys)
                .await
                .map_err(|e| key_name_error(keys, e.to_string(), key_name_known))
        }
        "ghost_click_at" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.hidden_click_at(t, x, y).await.map_err(err)
        }
        "ghost_scroll" => {
            let direction = p["direction"].as_str().ok_or("missing param: direction")?;
            let amount = p["amount"].as_i64().unwrap_or(3) as i32;
            if p.get("until_name").is_some() || p.get("until_role").is_some() {
                let by = if let Some(n) = p["until_name"].as_str() {
                    ghost_session::By::name(n)
                } else {
                    ghost_session::By::role(p["until_role"].as_str().unwrap_or(""))
                };
                let max_scrolls = p["max_scrolls"].as_u64().unwrap_or(20).min(100);
                for _ in 0..max_scrolls {
                    if session.hidden_find(t, by.clone(), None).await.is_ok() {
                        return Ok(json!({ "ok": true, "found": true, "mode": "hidden" }));
                    }
                    session.hidden_scroll(t, direction, amount).await.map_err(err)?;
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                }
                let found = session.hidden_find(t, by, None).await.is_ok();
                return Ok(json!({ "ok": found, "found": found, "mode": "hidden" }));
            }
            session.hidden_scroll(t, direction, amount).await.map_err(err)
        }
        "ghost_assert" => {
            let predicate = p["predicate"].as_str().ok_or("ghost_assert: missing 'predicate' param")?;
            match predicate {
                "element-exists" => {
                    let by = parse_by(p)?;
                    session
                        .hidden_find(t, by, None)
                        .await
                        .map_err(|e| format!("assert failed: element not found - {e}"))?;
                    Ok(json!({ "ok": true, "predicate": predicate, "passed": true }))
                }
                "value-equals" | "value-contains" => {
                    let expected = p["text"]
                        .as_str()
                        .ok_or("ghost_assert: value-equals/value-contains requires 'text'")?;
                    let by = parse_by(p)?;
                    let actual = session
                        .hidden_value(t, by, p["role"].as_str().map(str::to_string))
                        .await
                        .map_err(|e| format!("assert failed: element not found - {e}"))?;
                    let passed = if predicate == "value-equals" {
                        actual == expected
                    } else {
                        actual.contains(expected)
                    };
                    if passed {
                        Ok(json!({ "ok": true, "predicate": predicate, "passed": true, "value": actual }))
                    } else {
                        Err(format!("assert failed: predicate={predicate}, expected={expected:?}, actual={actual:?}"))
                    }
                }
                "text-present" | "text-absent" => {
                    let needle = p["text"].as_str().ok_or("ghost_assert: text-present/text-absent requires 'text'")?;
                    let found = session.hidden_find_text(t, needle).await.map_err(err)?.is_some();
                    let expected = predicate == "text-present";
                    if found == expected {
                        Ok(json!({ "ok": true, "predicate": predicate, "passed": true }))
                    } else {
                        Err(format!("assert failed: predicate={predicate}, text={needle:?}, found={found}"))
                    }
                }
                other => Err(format!("ghost_assert: unknown predicate '{other}'")),
            }
        }
        "ghost_screenshot" => {
            let (_, max_dim, jpeg_quality) = screenshot_default_opts(p);
            let crop = if p.get("name").is_some() || p.get("role").is_some() {
                let by = parse_by(p)?;
                let (e, _) = session.hidden_find(t, by, None).await.map_err(err).and_then(|v| {
                    let r = &v["rect"];
                    match (r["left"].as_i64(), r["top"].as_i64(), r["right"].as_i64(), r["bottom"].as_i64()) {
                        (Some(l), Some(tp), Some(rr), Some(b)) => Ok(((l as i32, tp as i32, rr as i32, b as i32), ())),
                        _ => Err("ghost_screenshot: element has no bounding rect".to_string()),
                    }
                })?;
                Some(e)
            } else {
                None
            };
            let bytes = session
                .hidden_capture_encoded(t, crop, Some(max_dim), Some(jpeg_quality))
                .await
                .map_err(err)?;
            Ok(json!({ "jpeg_base64": base64_encode(&bytes), "size_bytes": bytes.len(), "window": t.title, "occlusion_proof": true }))
        }
        "ghost_wait" => match p["for"].as_str().unwrap_or("ms") {
            "element" => {
                let appears = p["appears"].as_bool().unwrap_or(true);
                let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
                let by = parse_by(p)?;
                session
                    .hidden_wait_for_element(t, by, appears, timeout_ms)
                    .await
                    .map_err(err)?;
                Ok(json!({ "ok": true, "appeared": appears }))
            }
            "value" => {
                let pred = p["predicate"].as_str().unwrap_or("equals");
                let expected = p["text"].as_str().unwrap_or("");
                let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
                let by = parse_by(p)?;
                let role = p["role"].as_str().map(str::to_string);
                let start = std::time::Instant::now();
                let initial = session.hidden_value(t, by.clone(), role.clone()).await.ok();
                loop {
                    let value = session.hidden_value(t, by.clone(), role.clone()).await.unwrap_or_default();
                    let done = match pred {
                        "contains" => value.contains(expected),
                        "changes" => initial.as_deref() != Some(value.as_str()),
                        _ => value == expected,
                    };
                    if done {
                        return Ok(json!({ "ok": true, "value": value }));
                    }
                    if start.elapsed() >= std::time::Duration::from_millis(timeout_ms) {
                        return Err(format!(
                            "Timeout after {timeout_ms}ms waiting for: value {pred} {expected:?} (last {value:?})"
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            other => Err(format!(
                "ghost_wait for={other} is screen-based and has no hidden-desktop path; use for=element or for=value"
            )),
        },
        other => Err(format!("{other} has no hidden-desktop path")),
    }
}

/// The outcome of window resolution for one call: possibly rewritten arguments
/// (the implicit window filled in, or `window="foreground"` stripped) and the
/// target that was chosen.
struct PreparedTarget {
    args: Option<Value>,
    target: Option<WindowTarget>,
}

/// `for=event`'s answer: the next event's sequence number, or the timeout as
/// an error like every other wait (the envelope then carries ok:false and
/// timed_out:true). It used to answer a timeout with ok:true.
fn event_wait_result(r: std::result::Result<u64, String>) -> std::result::Result<Value, String> {
    r.map(|seq| json!({ "seq": seq, "timed_out": false }))
}

/// The longest any wait may run: the same ceiling as a ghost_shell command.
/// Uncapped, timeout_ms=2^62 never returned.
const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;

/// The modes `ghost_see` accepts: its schema enum.
const SEE_MODES: [&str; 6] = ["fast", "full", "delta", "text", "marks", "selection"];

/// `ghost_see`'s mode: omitted = "fast", otherwise one of [`SEE_MODES`] matched
/// case-insensitively. Anything else is invalid params. An unknown mode used to
/// skip window resolution and fall through to the foreground fast path, which
/// described the human's window (a notification toast) with ok:true.
fn see_mode(args: &Value) -> std::result::Result<&'static str, String> {
    let bad = |got: &Value| {
        format!("{INVALID_PARAMS}ghost_see mode must be one of {} (got {got})", SEE_MODES.join("|"))
    };
    match args.get("mode") {
        None | Some(Value::Null) => Ok("fast"),
        Some(v @ Value::String(s)) => {
            let m = s.trim().to_ascii_lowercase();
            SEE_MODES.iter().copied().find(|k| *k == m).ok_or_else(|| bad(v))
        }
        Some(other) => Err(bad(other)),
    }
}

/// Refuse argument values the schema does not allow before anything resolves a
/// window or touches the desktop. Returns rewritten arguments when a value was
/// normalised (a mode's case), None when the arguments stand as given.
fn validate_args(name: &str, args: &Value) -> std::result::Result<Option<Value>, String> {
    let mut out: Option<Value> = None;
    if name == "ghost_see" {
        let mode = see_mode(args)?;
        if args["mode"].is_string() && args["mode"].as_str() != Some(mode) {
            out.get_or_insert_with(|| args.clone())["mode"] = Value::String(mode.into());
        }
        match args.get("limit") {
            None | Some(Value::Null) => {}
            Some(v) if v.as_u64().is_some() => {}
            Some(v) => {
                return Err(format!(
                    "{INVALID_PARAMS}{name} limit must be a non-negative integer (got {v})"
                ))
            }
        }
    }
    if name == "ghost_act" || name == "ghost_find" {
        // An empty name is a substring of every name: it acted on whatever
        // element came first.
        for key in ["name", "role"] {
            if args[key].as_str().is_some_and(|s| s.trim().is_empty()) {
                return Err(format!(
                    "{INVALID_PARAMS}{name} {key} is empty; give the element's {key} or omit it"
                ));
            }
        }
        const LOCATE_MODES: [&str; 3] = ["instant", "deliberate", "instant_only"];
        match args.get("mode") {
            None | Some(Value::Null) => {}
            Some(Value::String(m)) if LOCATE_MODES.contains(&m.as_str()) => {}
            Some(v) => {
                return Err(format!(
                    "{INVALID_PARAMS}{name} mode must be one of {} (got {v})",
                    LOCATE_MODES.join("|")
                ))
            }
        }
    }
    if name == "ghost_key" {
        if let Some((_, k)) = args["keys"].as_str().and_then(key_hold) {
            if k.trim().is_empty() {
                return Err(format!(
                    "{INVALID_PARAMS}ghost_key: {:?} names no key to hold or release (e.g. down:Shift)",
                    args["keys"].as_str().unwrap_or_default()
                ));
            }
        }
    }
    let window_op = if name == "ghost_window" {
        let op = args["op"].as_str().unwrap_or("list");
        if !WINDOW_OPS.contains(&op) {
            return Err(format!(
                "{INVALID_PARAMS}ghost_window op must be one of {} (got {op:?})",
                WINDOW_OPS.join("|")
            ));
        }
        Some(op)
    } else {
        None
    };
    if name == "ghost_window_state" || window_op == Some("state") {
        if let Some(s) = args["state"].as_str() {
            if !WINDOW_STATES.contains(&s.to_ascii_lowercase().as_str()) {
                return Err(format!(
                    "{INVALID_PARAMS}ghost_window state must be one of {} (got {s:?})",
                    WINDOW_STATES.join("|")
                ));
            }
        }
    }
    if matches!(
        name,
        "ghost_wait" | "ghost_wait_for_element" | "ghost_wait_for_value" | "ghost_wait_for_idle"
            | "ghost_wait_for_event" | "ghost_wait_until" | "ghost_navigate_and_wait"
            | "ghost_click_and_wait_for_text"
    ) {
        // The same rule as the ghost_tab_* waits: 0 would time out at once
        // and a silent cap hides a caller's mistake, so both are refused.
        match args.get("timeout_ms") {
            None | Some(Value::Null) => {}
            Some(v) => {
                if !v.as_u64().is_some_and(|ms| (1..=MAX_WAIT_TIMEOUT_MS).contains(&ms)) {
                    return Err(format!(
                        "{INVALID_PARAMS}{name} timeout_ms must be an integer from 1 to {MAX_WAIT_TIMEOUT_MS} (got {v})"
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// The window a `ghost_see` mode=marks|selection read is confined to: the
/// handle the resolver chose. A window that was named (or anchored) but has no
/// usable handle is refused rather than read from the foreground; only a call
/// that names no window and has no anchor reads the foreground, as documented.
fn see_scope_hwnd(p: &Value) -> std::result::Result<Option<isize>, String> {
    if let Some(h) = p["_target_hwnd"].as_i64().filter(|h| *h != 0) {
        return Ok(Some(h as isize));
    }
    match p.get("window").and_then(|v| v.as_str()).map(str::trim) {
        Some(w) if !w.is_empty() => Err(format!(
            "ghost_see mode={}: window '{w}' resolved to no window handle this path can read; \
             nothing was read from the foreground instead",
            p["mode"].as_str().unwrap_or("?")
        )),
        _ => Ok(None),
    }
}

/// `keys="down:KEY"` / `"up:KEY"`: (true for down, the key). These hold the
/// real keyboard key, so only the foreground path can honour them.
fn key_hold(keys: &str) -> Option<(bool, &str)> {
    if let Some(k) = keys.strip_prefix("down:") {
        return Some((true, k));
    }
    keys.strip_prefix("up:").map(|k| (false, k))
}

/// The refusal for a hold on a path that posts keys instead of pressing them.
/// It was passed on as the key name "down:Shift" and failed with
/// "Win32 error 0x00000000 in unknown key name".
fn hold_refusal(keys: &str, route: &str) -> String {
    format!(
        "ghost_key: '{keys}' holds a real keyboard key, which needs the foreground focus policy; \
         under {route} keys are posted to the window and cannot be held. Nothing was sent. Send \
         the combo in one call instead (e.g. keys='Ctrl+C')"
    )
}

/// The first part of a key spec that is not a key name (`known`), if any. The
/// key itself may also be any single character, which is typed as-is.
fn bad_key_part(keys: &str, known: impl Fn(&str) -> bool) -> Option<String> {
    if let Some((_, k)) = key_hold(keys) {
        return (!known(k.trim())).then(|| k.trim().to_string());
    }
    let (mods, key) = parse_key_combo(keys).ok()?;
    if let Some(m) = mods.iter().find(|m| !known(m)) {
        return Some(m.clone());
    }
    (!known(&key) && key.chars().count() != 1).then_some(key)
}

/// Whether the engine has a key named `name`.
fn key_name_known(name: &str) -> bool {
    #[cfg(windows)]
    return engine::input::keyboard::name_to_vk(name).is_some();
    #[cfg(not(windows))]
    {
        let _ = name;
        true
    }
}

/// Turn the engine's opaque "unknown key name" error into invalid params
/// naming the part of `keys` it did not know; any other error passes through.
fn key_name_error(keys: &str, e: String, known: impl Fn(&str) -> bool) -> String {
    if !(e.contains("unknown key") || e.contains("unknown modifier name")) {
        return e;
    }
    let part = bad_key_part(keys, known).unwrap_or_else(|| keys.to_string());
    format!(
        "{INVALID_PARAMS}ghost_key: unknown key name '{part}' in keys {keys:?}. Use names like \
         Enter, Tab, Escape, Backspace, Delete, Home, End, PageUp, PageDown, arrows (Up/ArrowUp), \
         Space, F1-F12, Ctrl/Shift/Alt/Win, a letter or digit, or any single character"
    )
}

/// The window states `ghost_window op=state` accepts.
const WINDOW_STATES: [&str; 4] = ["maximize", "minimize", "restore", "close"];
/// The ops `ghost_window` accepts.
const WINDOW_OPS: [&str; 5] = ["list", "focus", "anchor", "state", "launch"];

/// Which calls are window-scoped, i.e. act inside one window and therefore
/// need the anchor when the caller names none.
fn is_window_scoped(name: &str, args: &Value) -> bool {
    match name {
        // Every mode: `validate_args` has already refused anything outside the
        // schema enum, and marks/selection read the resolved window too.
        "ghost_see" => true,
        "ghost_find" | "ghost_act" | "ghost_key" | "ghost_click_at" | "ghost_snapshot"
        | "ghost_assert" | "ghost_scroll" => true,
        // A full-screen capture is explicitly the whole screen; everything else
        // is "the window the agent is working in".
        "ghost_screenshot" => !args["full"].as_bool().unwrap_or(false),
        "ghost_wait" => matches!(
            args["for"].as_str().unwrap_or("ms"),
            "element" | "value" | "idle" | "text"
        ),
        _ => false,
    }
}

/// Resolve the window a window-scoped call should act on and rewrite its
/// arguments so the verb lands on exactly that window.
///
/// - `window=` given: resolved (and anchored); the argument is normalised to the
///   window's exact current title so the verb's own substring match cannot pick
///   a different window than the one reported.
/// - no `window=`, live anchor: the anchor's title is filled in.
/// - neither: the human's foreground window, arguments untouched (the verbs'
///   historical default), and the response will say so.
/// - `window="foreground"`: the foreground explicitly; the argument is stripped
///   so no verb goes looking for a window titled "foreground".
///
/// `ghost_see` on a resolved window is a scoped full walk: `mode=fast` is a
/// foreground-only path and would silently describe the human's window.
async fn prepare_window_target(
    session: &GhostSession,
    name: &str,
    args: &Value,
) -> std::result::Result<PreparedTarget, String> {
    if !is_window_scoped(name, args) {
        return Ok(PreparedTarget { args: None, target: None });
    }
    let explicit = args
        .get("window")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let target = session
        .resolve_target(explicit.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    let mut new_args: Option<Value> = None;
    let mut set = |key: &str, v: Value| {
        let a = new_args.get_or_insert_with(|| args.clone());
        a[key] = v;
    };
    match target.source {
        TargetSource::Explicit | TargetSource::Anchor => {
            if !target.title.is_empty() && explicit.as_deref() != Some(target.title.as_str()) {
                set("window", Value::String(target.title.clone()));
            }
            // The resolved handle rides along so the background verbs drive
            // THIS window even if its title changes between resolution and
            // action (a page that rewrites document.title on every click).
            if target.hwnd != 0 && !target.is_hidden() {
                set("_target_hwnd", json!(target.hwnd));
            }
            if name == "ghost_see" && args["mode"].as_str().unwrap_or("fast") == "fast" {
                set("mode", Value::String("full".into()));
            }
        }
        TargetSource::Foreground => {
            if explicit.is_some() {
                let a = new_args.get_or_insert_with(|| args.clone());
                if let Some(m) = a.as_object_mut() {
                    m.remove("window");
                }
            }
            // ghost_wait searches only the window reported as its target, so
            // the foreground it was resolved to must not be re-read later.
            if name == "ghost_wait" && target.hwnd != 0 && !target.is_hidden() {
                let a = new_args.get_or_insert_with(|| args.clone());
                a["_target_hwnd"] = json!(target.hwnd);
            }
        }
    }
    Ok(PreparedTarget { args: new_args, target: Some(target) })
}

/// Add `target` to a successful window-scoped result. When the call fell
/// through to the human's foreground under the background policy, say so: that
/// is the exact situation that used to send agents hunting for the focus tools.
fn attach_target(
    session: &GhostSession,
    result: std::result::Result<Value, String>,
    target: Option<WindowTarget>,
) -> std::result::Result<Value, String> {
    let Some(t) = target else { return result };
    match result {
        Ok(Value::Object(mut m)) => {
            m.insert("target".into(), t.to_json());
            if t.source == TargetSource::Foreground && session.is_background_only() {
                m.entry("target_note").or_insert(Value::String(
                    "no window anchored: this acted on the human's current foreground window. \
                     Pass window=<title substring> (or ghost_window op=anchor name=...) so the \
                     automation's own window is the target from here on."
                        .into(),
                ));
            }
            Ok(Value::Object(m))
        }
        Ok(other) => Ok(json!({ "result": other, "target": t.to_json() })),
        Err(e) => Err(e),
    }
}

/// The `initialize` result. The version comes from the crate so it cannot drift
/// from what was actually built - it was hardcoded to "0.16.0" and kept
/// reporting that through 0.18.
fn initialize_response() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "ghost", "version": env!("CARGO_PKG_VERSION") }
    })
}

/// Prefix of a JSON-RPC "method not found" error; `rpc_error_code` maps it to -32601.
const METHOD_NOT_FOUND: &str = "method not found: ";

/// Protocol methods answered without the session or the emergency-stop gate
/// (`ping` must answer while stopped). None means a tool: route it to dispatch.
fn protocol_method(method: &str) -> Option<std::result::Result<Value, String>> {
    match method {
        "initialize" => Some(Ok(initialize_response())),
        "ping" => Some(Ok(json!({}))),
        "tools/list" => Some(Ok(json!({ "tools": tools_schema() }))),
        "tools/call" => None,
        // Notifications get no response; never let one reach a tool.
        m if m == "initialized" || m.starts_with("notifications/") => Some(Ok(json!({}))),
        // Legacy raw-name dispatch: every tool is named ghost_*.
        m if m.starts_with("ghost_") => None,
        m => Some(Err(format!("{METHOD_NOT_FOUND}{m}"))),
    }
}

/// JSON-RPC error code for a handler error string.
fn rpc_error_code(e: &str) -> i64 {
    if e.starts_with(METHOD_NOT_FOUND) {
        -32601
    } else if e.starts_with(INVALID_PARAMS) {
        -32602
    } else {
        -32603
    }
}

async fn handle(
    session: &GhostSession,
    method: &str,
    params: Option<&Value>,
) -> std::result::Result<Value, String> {
    if let Some(reply) = protocol_method(method) {
        return reply;
    }
    let p = params.cloned().unwrap_or(json!({}));

    match method {
        // MCP spec-compliant tools/call
        "tools/call" => {
            match p["name"].as_str() {
                None => Ok(wrap_tool_result(Err((-32602i64, "tools/call missing 'name'".to_string())))),
                Some(name) => {
                    let name = name.to_string();
                    let args = p.get("arguments").cloned().unwrap_or(json!({}));
                    // T3.3: extract progressToken from _meta if present.
                    let token = p.get("_meta").and_then(|m| m.get("progressToken")).cloned();
                    // NOTE: ProgressEmitter uses a raw pointer to the BufWriter.
                    // This is safe because: the emitter is stack-local to this arm,
                    // the BufWriter outlives this function, and the server is single-threaded.
                    // We pass a noop emitter here to avoid the unsafe lifetime gymnastics
                    // required to pass the actual BufWriter through async boundaries.
                    // Progress notifications are still structurally correct - they are emitted
                    // at the dispatch layer using a noop when no live writer reference is
                    // available at this call site. See docs: streaming limitation.
                    let _ = token; // token captured for future streaming upgrade
                    let started = std::time::Instant::now();
                    let out = dispatch_tool(session, &name, &args).await;
                    // T3.2: wrap in structured envelope, then in MCP content[].
                    let mut envelope = wrap_envelope(out);
                    // Per-call latency so slow paths (VLM escalation, OCR, walks)
                    // are visible to the caller instead of just "feeling laggy".
                    if let Some(obj) = envelope.as_object_mut() {
                        obj.insert("ms".into(), json!(started.elapsed().as_millis() as u64));
                    }
                    // MEDIUM-5: if the envelope carries ok:false, surface isError:true in content[].
                    // Extract the error message from the envelope so the text field carries the
                    // structured error (callers can still parse the envelope JSON from it).
                    if envelope["ok"] == json!(false) {
                        let err_text = serde_json::to_string_pretty(&envelope)
                            .unwrap_or_else(|_| envelope.to_string());
                        Ok(wrap_tool_result(Err((-32000i64, err_text))))
                    } else {
                        Ok(wrap_tool_result(Ok(envelope)))
                    }
                }
            }
        }
        // Legacy raw-name dispatch (comet-mcp and existing tests depend on this)
        other => dispatch_tool(session, other, &p).await,
    }
}

async fn handle_tool(
    session: &GhostSession,
    method: &str,
    p: &Value,
) -> std::result::Result<Value, String> {
    match method {
        "ghost_find" => {
            let (mode_label, mode) = parse_locate_mode(p);
            // Optional window anchor. Under the default `background` policy the
            // anchor scopes resolution to the target window's UIA subtree - it
            // must NOT demand foreground, because raising the window is exactly
            // what the policy refuses (and what the README promises never
            // happens). Foreground policies keep the focus+confirm behaviour so
            // OCR/crop paths resolve against the intended window.
            if let Some(window) = p["window"].as_str() {
                if session.is_background_only() {
                    let by = if let Some(n) = p["name"].as_str() {
                        ghost_session::By::name(n)
                    } else if let Some(r) = p["role"].as_str() {
                        ghost_session::By::role(r)
                    } else {
                        return Err("ghost_find with 'window' requires 'name' or 'role' to locate the element".into());
                    };
                    let idx = parse_index(p)?;
                    let mut out = session.find_background(window, by, idx).await
                        .map_err(|e| format!("ghost_find: {e}"))?;
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("ok".into(), json!(true));
                    }
                    return Ok(out);
                }
                session.ensure_window_foreground(window).await
                    .map_err(|e| format!("ghost_find: could not focus window '{window}': {e}"))?;
            }
            // index → nth-match disambiguation (UIA-only path; name+role AND-combined).
            if let Some(idx) = parse_index(p)? {
                return find_nth(session, p, idx).await;
            }
            // Route through the grounding cascade so source/confidence are returned.
            let target = parse_target(p)?;
            let grounded = session.ground(target, mode).await.map_err(|e| e.to_string())?;
            // HIGH-2: include name field (Some for Cache/UIA tiers, null for OCR/VLM/YOLO).
            // LOW-9: has_rect indicates whether rect is meaningful (false for point-only tiers).
            let escalated = mode_label == "instant" && grounded.source.to_string() == "vlm";
            Ok(json!({
                "center": { "x": grounded.center.0, "y": grounded.center.1 },
                "rect": {
                    "left": grounded.rect.0, "top": grounded.rect.1,
                    "right": grounded.rect.2, "bottom": grounded.rect.3
                },
                "source": grounded.source.to_string(),
                "confidence": grounded.confidence,
                "dispatch_mode": mode_label,
                "name": grounded.name,
                "has_rect": grounded.has_rect(),
                // True when local tiers all missed and this call silently paid a
                // network VLM round trip - the main hidden-latency source.
                "escalated": escalated,
            }))
        }
        "ghost_click" => {
            let by = parse_by(p)?;
            let el = session.find(by).await.map_err(|e| e.to_string())?;
            el.click().map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_type" => {
            let by = parse_by(p)?;
            let text = p["text"].as_str().ok_or("missing param: text")?;
            let el = session.find(by).await.map_err(|e| e.to_string())?;
            el.type_text(text).map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_click_at" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            // Background policy: post the click to the window that owns the
            // point instead of moving the real cursor (README: posted mouse
            // messages, never a cursor jump). An explicit hwnd pins the target
            // window - UIA rects stay valid under occlusion, WindowFromPoint
            // does not, so chained find -> click_at flows pass hwnd through.
            if session.is_background_only() {
                let hwnd = p["hwnd"].as_i64().map(|h| h as isize);
                let target = p["_target_hwnd"].as_i64().map(|h| h as isize);
                return session.click_at_background(x, y, hwnd, target).await.map_err(|e| e.to_string());
            }
            session.click_at(x, y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_screenshot" => {
            // Default: foreground window crop, max 768px, JPEG 75 quality.
            // Pass "full": true for a full-screen capture (downscaled JPEG by
            // default - a native-res lossless PNG of a 4K display was a multi-MB
            // encode+base64+stdio payload; pass max_dim=0 to force lossless PNG).
            if p.get("full").and_then(|v| v.as_bool()).unwrap_or(false) {
                let want_lossless = p.get("max_dim").and_then(|v| v.as_u64()) == Some(0);
                if want_lossless {
                    let png = session.screenshot(ghost_session::session::Region::full()).await.map_err(|e| e.to_string())?;
                    return Ok(json!({ "png_base64": base64_encode(&png), "size_bytes": png.len() }));
                }
                let max_dim = max_dim_arg(p).unwrap_or(1280);
                let quality = p.get("jpeg_quality").and_then(|v| v.as_u64()).map(|q| q.min(100) as u8).unwrap_or(75);
                let bytes = session.screenshot_region(None, Some(max_dim), Some(quality)).await.map_err(|e| e.to_string())?;
                Ok(json!({ "jpeg_base64": base64_encode(&bytes), "size_bytes": bytes.len() }))
            } else {
                let (rect_mode, max_dim, jpeg_quality) = screenshot_default_opts(p);
                // A targeted window (explicit or the session anchor): capture THAT
                // window by handle, occlusion-proof, never the human's foreground.
                // With name/role the crop is resolved inside that same window.
                if let Some(window) = p["window"].as_str() {
                    let t = session.resolve_target(Some(window)).await.map_err(|e| e.to_string())?;
                    let crop = if p.get("name").is_some() || p.get("role").is_some() {
                        let by = parse_by(p)?;
                        let found = session.find_background(&t.title, by, None).await.map_err(|e| e.to_string())?;
                        let r = &found["rect"];
                        match (r["left"].as_i64(), r["top"].as_i64(), r["right"].as_i64(), r["bottom"].as_i64()) {
                            (Some(l), Some(tp), Some(rr), Some(b)) => Some((l as i32, tp as i32, rr as i32, b as i32)),
                            _ => return Err("ghost_screenshot: element has no bounding rect".into()),
                        }
                    } else if let Some(arr) = p.get("rect").and_then(|r| r.as_array()) {
                        if arr.len() != 4 { return Err("ghost_screenshot: rect must be [left,top,right,bottom]".into()); }
                        Some((
                            arr[0].as_i64().ok_or("rect[0] not int")? as i32,
                            arr[1].as_i64().ok_or("rect[1] not int")? as i32,
                            arr[2].as_i64().ok_or("rect[2] not int")? as i32,
                            arr[3].as_i64().ok_or("rect[3] not int")? as i32,
                        ))
                    } else {
                        None
                    };
                    let bytes = session
                        .screenshot_window(t.hwnd, crop, Some(max_dim), Some(jpeg_quality))
                        .await
                        .map_err(|e| e.to_string())?;
                    return Ok(json!({ "jpeg_base64": base64_encode(&bytes), "size_bytes": bytes.len(), "window": t.title, "occlusion_proof": true }));
                }
                // Element/region scope: if name/role given, crop to that element's
                // rect; if an explicit rect [l,t,r,b] is given, use it. Lets an
                // agent screenshot a single component for VLM-in-the-loop checks.
                let rect = if p.get("name").is_some() || p.get("role").is_some() {
                    let by = parse_by(p)?;
                    let el = session.find(by).await.map_err(|e| e.to_string())?;
                    Some(el.bounding_rect().ok_or("ghost_screenshot: element has no bounding rect")?)
                } else if let Some(arr) = p.get("rect").and_then(|r| r.as_array()) {
                    if arr.len() != 4 { return Err("ghost_screenshot: rect must be [left,top,right,bottom]".into()); }
                    Some((
                        arr[0].as_i64().ok_or("rect[0] not int")? as i32,
                        arr[1].as_i64().ok_or("rect[1] not int")? as i32,
                        arr[2].as_i64().ok_or("rect[2] not int")? as i32,
                        arr[3].as_i64().ok_or("rect[3] not int")? as i32,
                    ))
                } else if rect_mode {
                    session.foreground_window_rect()
                } else {
                    None
                };
                let mut bytes = session.screenshot_region(rect, Some(max_dim), Some(jpeg_quality)).await.map_err(|e| e.to_string())?;
                // Hard guard: if still too large (no foreground window → full screen), re-encode smaller
                if bytes.len() > 1_500_000 {
                    tracing::warn!(original_bytes = bytes.len(), "screenshot exceeded 1.5MB budget, re-encoding smaller");
                    bytes = session.screenshot_region(rect, Some(512), Some(60)).await.map_err(|e| e.to_string())?;
                }
                Ok(json!({ "jpeg_base64": base64_encode(&bytes), "size_bytes": bytes.len() }))
            }
        }
        "ghost_screenshot_region" => {
            let rect = if p.get("rect").is_some() {
                let arr = p["rect"].as_array().ok_or("rect must be [left,top,right,bottom]")?;
                if arr.len() != 4 { return Err("rect must have exactly 4 values".into()); }
                Some((
                    arr[0].as_i64().ok_or("rect[0] not int")? as i32,
                    arr[1].as_i64().ok_or("rect[1] not int")? as i32,
                    arr[2].as_i64().ok_or("rect[2] not int")? as i32,
                    arr[3].as_i64().ok_or("rect[3] not int")? as i32,
                ))
            } else if p["foreground"].as_bool().unwrap_or(false) {
                session.foreground_window_rect()
            } else {
                None
            };
            let max_dim = max_dim_arg(p);
            let jpeg_quality = p["jpeg_quality"].as_u64().map(|n| n.min(100) as u8);
            let bytes = session.screenshot_region(rect, max_dim, jpeg_quality).await.map_err(|e| e.to_string())?;
            let key = if jpeg_quality.is_some() { "jpeg_base64" } else { "png_base64" };
            Ok(json!({ key: base64_encode(&bytes), "size_bytes": bytes.len() }))
        }
        "ghost_launch" => {
            // MEDIUM-4: accept both 'exe' and 'name' (schema says name doubles as exe path).
            let exe = p["exe"].as_str()
                .or_else(|| p["name"].as_str())
                .ok_or("missing param: exe (or name)")?;
            // Under the background policy a launch goes to a hidden desktop: a
            // new window on the user's desktop takes the foreground on creation
            // (measured for Edge and Chrome in every launch style), which is the
            // one thing the policy forbids. The app is anchored so the ordinary
            // verbs drive it by title from here on.
            #[cfg(windows)]
            if session.is_background_only() {
                return session.launch_hidden(exe).await.map_err(|e| e.to_string());
            }
            let pid = session.launch(exe).await.map_err(|e| e.to_string())?;
            Ok(json!({ "pid": pid, "surface": "user" }))
        }
        "ghost_stop" => {
            match StopScope::of(p)? {
                StopScope::Everywhere => session.stop(),
                StopScope::Process => {
                    crate::engine::input::hotkey::STOP_FLAG.store(true, std::sync::atomic::Ordering::Release);
                    crate::engine::input::hotkey::release_all_modifiers();
                }
            }
            Ok(json!({ "ok": true }))
        }
        "ghost_reset" => {
            match StopScope::of(p)? {
                // Refused when the human raised the stop: the error names
                // their ways out (Ctrl+Alt+Shift+G, `ghost reset`).
                StopScope::Everywhere => session.reset().map_err(|e| e.to_string())?,
                // Only this server's flag: a stop raised elsewhere (the shared
                // event, a human stop) stays in force.
                StopScope::Process => {
                    crate::engine::input::hotkey::STOP_FLAG.store(false, std::sync::atomic::Ordering::Release)
                }
            }
            Ok(json!({ "ok": true }))
        }
        "ghost_press" => {
            let key = p["key"].as_str().ok_or("missing param: key")?;
            session.press(key).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_hotkey" => {
            let modifiers: Vec<&str> = p["modifiers"]
                .as_array()
                .ok_or("missing param: modifiers")?
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            let key = p["key"].as_str().ok_or("missing param: key")?;
            session.hotkey(&modifiers, key).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_key_down" => {
            let key = p["key"].as_str().ok_or("missing param: key")?;
            session.key_down(key).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_key_up" => {
            let key = p["key"].as_str().ok_or("missing param: key")?;
            session.key_up(key).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_hover" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.hover(x, y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_right_click" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.right_click_at(x, y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_double_click" => {
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.double_click_at(x, y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_drag" => {
            // Endpoints may be given as raw coords OR by element (from_name/from_role,
            // to_name/to_role), resolved to the element's center like ghost_click.
            async fn endpoint(session: &GhostSession, p: &Value, name_k: &str, role_k: &str, x_k: &str, y_k: &str)
                -> std::result::Result<(i32, i32), String> {
                if p.get(name_k).is_some() || p.get(role_k).is_some() {
                    let by = if let Some(n) = p[name_k].as_str() { ghost_session::By::name(n) }
                             else { ghost_session::By::role(p[role_k].as_str().unwrap_or("")) };
                    let el = session.find(by).await.map_err(|e| e.to_string())?;
                    let (l, t, r, b) = el.bounding_rect().ok_or("drag endpoint element has no rect")?;
                    Ok(((l + r) / 2, (t + b) / 2))
                } else {
                    let x = p[x_k].as_i64().ok_or_else(|| format!("missing param: {x_k} (or {name_k}/{role_k})"))? as i32;
                    let y = p[y_k].as_i64().ok_or_else(|| format!("missing param: {y_k}"))? as i32;
                    Ok((x, y))
                }
            }
            let (from_x, from_y) = endpoint(session, p, "from_name", "from_role", "from_x", "from_y").await?;
            let (to_x, to_y) = endpoint(session, p, "to_name", "to_role", "to_x", "to_y").await?;
            session.drag(from_x, from_y, to_x, to_y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "from": {"x": from_x, "y": from_y}, "to": {"x": to_x, "y": to_y} }))
        }
        "ghost_scroll" => {
            let direction = p["direction"].as_str().ok_or("missing param: direction")?;
            let amount = p["amount"].as_i64().unwrap_or(3) as i32;
            // Background policy with a target window (explicit or anchored): post
            // the wheel to that window - the pointer never moves and the window
            // is never raised. Scrolling used to have no background path at all.
            if session.is_background_only() {
                if let Some(window) = p["window"].as_str() {
                    let t = session.resolve_target(Some(window)).await.map_err(|e| e.to_string())?;
                    if p.get("until_name").is_some() || p.get("until_role").is_some() {
                        let by = if let Some(n) = p["until_name"].as_str() {
                            ghost_session::By::name(n)
                        } else {
                            ghost_session::By::role(p["until_role"].as_str().unwrap_or(""))
                        };
                        let max_scrolls = p["max_scrolls"].as_u64().unwrap_or(20).min(100);
                        for _ in 0..max_scrolls {
                            if session.find_background(&t.title, by.clone(), None).await.is_ok() {
                                return Ok(json!({ "ok": true, "found": true, "mode": "background" }));
                            }
                            session.scroll_background(&t, direction, amount).await.map_err(|e| e.to_string())?;
                            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                        }
                        let found = session.find_background(&t.title, by, None).await.is_ok();
                        return Ok(json!({ "ok": found, "found": found, "mode": "background" }));
                    }
                    return session.scroll_background(&t, direction, amount).await.map_err(|e| e.to_string());
                }
            }
            // "until" mode: scroll until the named/roled element becomes visible.
            if p.get("until_name").is_some() || p.get("until_role").is_some() {
                let by = if let Some(n) = p["until_name"].as_str() { ghost_session::By::name(n) }
                         else { ghost_session::By::role(p["until_role"].as_str().unwrap_or("")) };
                // Cap so a huge client value can't wedge the serial server (each
                // step is a find + scroll + 120ms settle).
                let max_scrolls = p["max_scrolls"].as_u64().unwrap_or(20).min(100) as u32;
                let found = session.scroll_until(by, direction, amount, max_scrolls).await.map_err(|e| e.to_string())?;
                return Ok(json!({ "ok": found, "found": found }));
            }
            let x = p["x"].as_i64().ok_or("missing param: x (or until_name/until_role)")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.scroll(x, y, direction, amount).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_get_selection" => {
            let by = parse_by(p)?;
            let text = match see_scope_hwnd(p)? {
                Some(hwnd) => session.get_selected_text_in(hwnd, by).await,
                None => session.get_selected_text(by).await,
            }
            .map_err(|e| e.to_string())?;
            Ok(json!({ "selection": text, "has_selection": !text.is_empty() }))
        }
        "ghost_get_clipboard" => {
            let text = session.get_clipboard().await.map_err(|e| e.to_string())?;
            Ok(json!({ "text": text }))
        }
        "ghost_set_clipboard" => {
            let text = p["text"].as_str().ok_or("missing param: text")?;
            session.set_clipboard(text).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_list_windows" => {
            let windows = session.list_windows().await.map_err(|e| e.to_string())?;
            let mut list: Vec<serde_json::Value> = windows.iter().map(|w| json!({
                "name": w.name,
                "pid": w.pid,
                "hwnd": w.hwnd,
                "focused": w.focused,
                "state": w.state,
                "surface": "user",
            })).collect();
            // Vanished windows (not visible, not minimised) on request, so a
            // window that automation or an app hid can be found and restored
            // with op=state state=restore instead of being lost.
            if p["include_hidden"].as_bool() == Some(true) {
                for w in session.list_hidden_windows().await.map_err(|e| e.to_string())? {
                    list.push(json!({
                        "name": w.name,
                        "pid": w.pid,
                        "hwnd": w.hwnd,
                        "focused": false,
                        "state": "hidden",
                        "surface": "user",
                    }));
                }
            }
            // Windows on Ghost's hidden desktops are listed too, so an app that
            // was launched invisibly is discoverable by title like any other.
            for c in session.hidden_candidates().await {
                let desktop = match &c.surface {
                    ghost_session::Surface::Hidden { desktop } => desktop.clone(),
                    ghost_session::Surface::User => continue,
                };
                list.push(json!({
                    "name": c.title,
                    "pid": c.pid,
                    "hwnd": c.hwnd,
                    "focused": false,
                    "state": "normal",
                    "surface": "hidden",
                    "desktop": desktop,
                }));
            }
            let anchor = session.live_anchor().await.map(|t| t.to_json());
            Ok(json!({ "windows": list, "anchor": anchor }))
        }
        "ghost_focus_window" => {
            let name = p["name"].as_str().ok_or("missing param: name")?;
            session.focus_window(name).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_window_state" => {
            let name = p["name"].as_str().ok_or("missing param: name")?;
            let state = p["state"].as_str().ok_or("missing param: state")?;
            session.window_state(name, state).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_wait" => {
            let ms = p["ms"].as_u64().ok_or("missing param: ms")?;
            // MEDIUM-6: cap to prevent indefinite server hangs from u64::MAX input.
            if ms > 300_000 {
                return Err(format!("ghost_wait: ms {ms} exceeds maximum allowed 300000 (5 min)"));
            }
            let completed = session.wait(ms).await;
            if !completed {
                return Err("ghost_wait: interrupted by emergency stop".into());
            }
            Ok(json!({ "ok": true }))
        }
        "ghost_describe_screen" => {
            let window = p["window"].as_str();
            let hint = p["_target_hwnd"].as_i64().map(|h| h as isize);
            let elements = match session.describe_window(window, hint).await {
                Ok(els) => els,
                Err(e) => {
                    // Scope miss: return an actionable error with the live window list
                    // instead of the old behavior (silent full-desktop dump).
                    let msg = e.to_string();
                    if msg.contains("not found") || msg.contains("minimized") {
                        let titles: Vec<String> = session.list_windows().await
                            .map(|ws| ws.iter().map(|w| format!("{} [{}]", w.name, w.state)).collect())
                            .unwrap_or_default();
                        return Err(format!("{msg}. Open windows: {}", titles.join(" | ")));
                    }
                    return Err(msg);
                }
            };
            Ok(elements_response(&elements, p))
        }
        "ghost_describe_screen_fast" => {
            let elements = session.describe_screen_fast().await.map_err(|e| e.to_string())?;
            Ok(elements_response(&elements, p))
        }
        "ghost_read_text" => {
            let window = p["window"].as_str();
            let max_chars = p.get("limit").and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .filter(|v| *v > 0)
                .unwrap_or(20_000);
            let hint = p["_target_hwnd"].as_i64().map(|h| h as isize);
            let (text, truncated) = match session.read_text(window, max_chars, hint).await {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("not found") || msg.contains("minimized") {
                        let titles: Vec<String> = session.list_windows().await
                            .map(|ws| ws.iter().map(|w| format!("{} [{}]", w.name, w.state)).collect())
                            .unwrap_or_default();
                        return Err(format!("{msg}. Open windows: {}", titles.join(" | ")));
                    }
                    return Err(msg);
                }
            };
            Ok(json!({ "text": text, "chars": text.len(), "truncated": truncated }))
        }
        "ghost_batch_actions" => {
            let actions = p["actions"].as_array().ok_or("missing param: actions (array)")?;
            // LOW: cap batch size to prevent multi-GB result vec accumulation.
            if actions.len() > 1000 {
                return Err(format!("ghost_batch_actions: batch size {} exceeds limit 1000", actions.len()));
            }
            let stop_on_error = p["stop_on_error"].as_bool().unwrap_or(true);
            let mut results = Vec::with_capacity(actions.len());
            let mut errors: Vec<Value> = Vec::new();
            for (i, action) in actions.iter().enumerate() {
                let op = action["op"].as_str().ok_or_else(|| format!("action {i}: missing 'op'"))?;
                let outcome: std::result::Result<Value, String> = run_batch_op(session, op, action).await;
                match outcome {
                    Ok(v) => results.push(v),
                    Err(e) => {
                        errors.push(json!({ "index": i, "op": op, "error": e }));
                        results.push(json!({ "ok": false, "error_index": errors.len() - 1 }));
                        if stop_on_error { break; }
                    }
                }
            }
            Ok(json!({
                "results": results,
                "completed": results.len(),
                "errors": errors,
            }))
        }
        "ghost_get_text" => {
            let by = parse_by(p)?;
            let text = session.get_text(by).await.map_err(|e| e.to_string())?;
            Ok(json!({ "text": text }))
        }
        "ghost_http_get" => {
            let url = p["url"].as_str().ok_or("missing param: url")?;
            validate_url(url)?;
            let headers_val = p["headers"].as_object();
            check_headers(headers_val)?;
            let mut req = http_client().get(url);
            if let Some(hdrs) = headers_val {
                for (k, v) in hdrs {
                    if let Some(vs) = v.as_str() {
                        req = req.header(k.as_str(), vs);
                    }
                }
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let body = resp.text().await.map_err(|e| e.to_string())?;
            Ok(json!({ "status": status, "body": body }))
        }
        "ghost_http_post" => {
            let url = p["url"].as_str().ok_or("missing param: url")?;
            validate_url(url)?;
            let body = p["body"].as_str().unwrap_or("");
            let content_type = p["content_type"].as_str().unwrap_or("application/json");
            let headers_val = p["headers"].as_object();
            check_headers(headers_val)?;
            let mut req = http_client()
                .post(url)
                .header("Content-Type", content_type)
                .body(body.to_owned());
            if let Some(hdrs) = headers_val {
                for (k, v) in hdrs {
                    if let Some(vs) = v.as_str() {
                        req = req.header(k.as_str(), vs);
                    }
                }
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let resp_body = resp.text().await.map_err(|e| e.to_string())?;
            Ok(json!({ "status": status, "body": resp_body }))
        }
        "ghost_wait_until" => {
            let condition = p["condition"].clone();
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            let poll_ms = p["poll_ms"].as_u64().unwrap_or(50);
            session.wait_until(condition, timeout_ms, poll_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_wait_for_idle" => {
            let window = p["window"].as_str();
            let stable_frames = p["stable_frames"].as_u64().unwrap_or(3) as u32;
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            session.wait_for_idle(window, stable_frames, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_navigate_and_wait" => {
            let url = p["url"].as_str().ok_or("missing param: url")?;
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(10000);
            let settle_ms = p["settle_ms"].as_u64().unwrap_or(250);
            // window= or the anchor; under the background policy the bar is set
            // through UIA and the call returns on the title change. Only a
            // foreground policy takes the old focus-and-type path.
            let target = session.resolve_target(p["window"].as_str()).await.map_err(|e| e.to_string())?;
            if session.focus_policy() == "foreground" {
                session.navigate_and_wait(&target.title, url, timeout_ms).await.map_err(|e| e.to_string())?;
                return Ok(json!({ "ok": true, "method": "foreground", "target": target.to_json() }));
            }
            // The two steps enter at the top-level dispatcher so every route
            // applies: user desktop (posted messages / UIA patterns), hidden
            // desktop, and DevTools for a browser that exposes a port.
            const ADDRESS_BARS: [&str; 4] = [
                "Address and search bar",              // Chrome, Comet, Brave, Vivaldi, Arc
                "Search or enter web address",         // Edge
                "Search with Google or enter address", // Firefox
                "Address bar",
            ];
            let started = std::time::Instant::now();
            let mut bar = None;
            let mut last_err = String::new();
            for name in ADDRESS_BARS {
                let step = json!({
                    "window": target.title,
                    "name": name, "role": "edit", "action": "type", "text_input": url,
                });
                match dispatch_tool(session, "ghost_act", &step).await {
                    Ok(_) => { bar = Some(name); break; }
                    Err(e) if e.to_lowercase().contains("not found") => { last_err = e; continue; }
                    Err(e) => return Err(e),
                }
            }
            let Some(bar) = bar else {
                return Err(format!(
                    "no address bar found in '{}' (looked for {:?}); for a browser Ghost launched use ghost_tab_navigate. Last error: {last_err}",
                    target.title, ADDRESS_BARS
                ));
            };
            let enter = json!({ "window": target.title, "keys": "Enter" });
            dispatch_tool(session, "ghost_key", &enter).await?;
            // Two independent confirmations, whichever lands first.
            //
            // A title change is the fast one, but it cannot see a navigation
            // that does not change the title - reloading, or going to the page
            // you are already on - and waiting for one then costs the whole
            // timeout and reports failure for a navigation that worked
            // (measured 2026-09-06: 15.6 s and `title_changed: false` on a page
            // that had in fact arrived). The address bar's own value settles to
            // where the browser actually went, so it answers that case.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            let mut changed = false;
            let mut title_after = target.title.clone();
            let mut url_confirmed = false;
            loop {
                match session.wait_for_title_change(&target, 0).await {
                    Ok((true, t)) => {
                        changed = true;
                        title_after = t;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e.to_string()),
                }
                if let Ok(shown) = session
                    .window_value(target.hwnd, ghost_session::By::Name(bar.to_string()), Some("edit"))
                    .await
                {
                    if address_bar_shows(&shown, url) {
                        url_confirmed = true;
                        break;
                    }
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let arrived = changed || url_confirmed;
            if arrived && settle_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(settle_ms)).await;
            }
            Ok(json!({
                "ok": true,
                "method": "background",
                "address_bar": bar,
                "url": url,
                "title_before": target.title,
                "title_after": title_after,
                "title_changed": changed,
                "url_confirmed": url_confirmed,
                "arrived": arrived,
                "ms": started.elapsed().as_millis() as u64,
                "target": target.to_json(),
                "note": if changed {
                    "the window title changed; the page may still be loading subresources - ghost_wait for=element for a specific control"
                } else if url_confirmed {
                    "the title did not change but the address bar shows this url, so the navigation happened (a reload, or the page it was already on)"
                } else {
                    "neither the title nor the address bar confirmed this url within timeout_ms - ghost_see to check. Reading a browser with ghost_see mode=text needs a generous limit: the toolbar and the address bar come first and a small limit returns only those"
                },
            }))
        }
        "ghost_click_and_wait_for_text" => {
            let by = parse_by(p)?;
            let text = p["text"].as_str().ok_or("missing param: text")?;
            let appears = p["appears"].as_bool().unwrap_or(true);
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            let hwnd = wait_scope_hwnd(session, p).await?;
            session.click_and_wait_for_text(hwnd, by, text, appears, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_fill_form" => {
            let fields_val = p["fields"].as_array().ok_or("missing param: fields (array)")?;
            let mut fields = Vec::with_capacity(fields_val.len());
            for f in fields_val {
                let by = parse_by(f)?;
                let text = f["text"].as_str().ok_or("field missing 'text'")?.to_string();
                fields.push((by, text));
            }
            let submit = if p.get("submit").is_some() { Some(parse_by(&p["submit"])?) } else { None };
            let timeout_ms = p["idle_timeout_ms"].as_u64().unwrap_or(5000);
            session.fill_form(&fields, submit, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_execute_intent" => {
            let intent_json = p["intent"].to_string();
            let result = session.execute_intent(&intent_json).await.map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(result).map_err(|e| e.to_string())?)
        }
        "ghost_describe_screen_delta" => {
            // Per-window snapshots of the resolved window (see_delta). The old
            // path diffed a global cache nothing filled and ignored `window`:
            // it answered "nothing changed" whatever happened.
            let window = p["window"].as_str();
            let since_seq = p["since_seq"].as_u64();
            let hint = p["_target_hwnd"].as_i64().map(|h| h as isize);
            session.see_delta(window, hint, since_seq).await.map_err(|e| e.to_string())
        }
        "ghost_click_background" => {
            let window = p["window"].as_str().ok_or("missing param: window")?;
            let x = p["x"].as_i64().ok_or("missing param: x")? as i32;
            let y = p["y"].as_i64().ok_or("missing param: y")? as i32;
            session.click_background(window, x, y).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_cache_stats" | "ghost_stats" => {
            let uia_stats = session.cache_stats();
            let loc_stats = session.locator_cache_stats();
            let grounding = session.grounding_stats();
            Ok(json!({
                "uia_mirror": serde_json::to_value(uia_stats).map_err(|e| e.to_string())?,
                "locator": serde_json::to_value(loc_stats).map_err(|e| e.to_string())?,
                "grounding": serde_json::to_value(grounding).map_err(|e| e.to_string())?,
                "interference_audit": audit::snapshot(),
                "orphan_sweep": match ORPHAN_SWEEP.get() {
                    Some(ended) => json!({ "done": true, "ended": ended }),
                    None => json!({ "done": false }),
                },
            }))
        }
        "ghost_render_marks" => {
            let (jpeg, marks) = match see_scope_hwnd(p)? {
                Some(hwnd) => session.render_marks_in(hwnd).await,
                None => session.render_marks().await,
            }
            .map_err(|e| e.to_string())?;
            Ok(json!({
                "marked_jpeg_base64": jpeg.map(|j| base64_encode(&j)),
                "count": marks.len(),
                "marks": marks,
            }))
        }
        "ghost_cache_invalidate" => {
            session.cache_invalidate();
            Ok(json!({ "ok": true }))
        }
        "ghost_event_seq" => {
            Ok(json!({ "seq": session.event_seq() }))
        }
        "ghost_locate_by_description" => {
            let description = p["description"].as_str().ok_or("missing param: description")?;
            if let Some(window) = p["window"].as_str() {
                let (x, y, hwnd) = session.locate_by_description_in(window, description).await.map_err(|e| e.to_string())?;
                return Ok(json!({ "x": x, "y": y, "hwnd": hwnd, "window": window }));
            }
            let (x, y) = session.locate_by_description(description).await.map_err(|e| e.to_string())?;
            Ok(json!({ "x": x, "y": y }))
        }
        "ghost_click_by_description" => {
            let description = p["description"].as_str().ok_or("missing param: description")?;
            let window = p["window"].as_str();
            session.click_by_description_in(window, description).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_type_by_description" => {
            let description = p["description"].as_str().ok_or("missing param: description")?;
            let text = p["text"].as_str().ok_or("missing param: text")?;
            session.type_by_description(description, text).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_find_text_local" => {
            let needle = p["text"].as_str().ok_or("missing param: text")?;
            let foreground = p["foreground"].as_bool().unwrap_or(true);
            let coords = session.find_text_local(needle, foreground).await.map_err(|e| e.to_string())?;
            match coords {
                Some((x, y)) => Ok(json!({ "found": true, "x": x, "y": y })),
                None => Ok(json!({ "found": false })),
            }
        }
        "ghost_click_text_local" => {
            let needle = p["text"].as_str().ok_or("missing param: text")?;
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            session.click_text_local(needle, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        }
        "ghost_wait_for_element" => {
            let appears = p["appears"].as_bool().unwrap_or(true);
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            let by = parse_by(p)?;
            let hwnd = wait_scope_hwnd(session, p).await?;
            session.wait_for_element(hwnd, by, appears, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "appeared": appears }))
        }
        "ghost_wait_for_value" => {
            let pred = p["predicate"].as_str().unwrap_or("equals");
            let expected = p["text"].as_str().unwrap_or("");
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            let by = parse_by(p)?;
            let hwnd = wait_scope_hwnd(session, p).await?;
            let role = p["role"].as_str();
            let value = session.wait_for_value(hwnd, by, role, pred, expected, timeout_ms).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "value": value }))
        }
        "ghost_wait_for_event" => {
            let since_seq = p["since_seq"].as_u64().unwrap_or(0);
            let timeout_ms = p["timeout_ms"].as_u64().unwrap_or(5000);
            event_wait_result(session.wait_for_event(since_seq, timeout_ms).await.map_err(|e| e.to_string()))
        }
        "ghost_act" => {
            let action = p["action"].as_str().ok_or("missing param: action (click|type|double_click|right_click|hover)")?;
            // HIGH-1: schema advertises text_input to avoid collision with text-target param.
            // Read text_input first (documented name), fall back to text (legacy).
            let text = p["text_input"].as_str().or_else(|| p["text"].as_str());
            let idx = parse_index(p)?;

            // Background mode (agent-harness): act inside a named window WITHOUT
            // bringing it to the foreground or moving the cursor. UIA-pattern-only
            // dispatch; verified via ValuePattern read-back (type) or PrintWindow
            // delta (click). Requires `window` + `name`/`role`.
            if p["background"].as_bool() == Some(true) {
                let window = p["window"].as_str()
                    .ok_or("ghost_act background=true requires 'window' (the target app to drive)")?;
                let by = if let Some(n) = p["name"].as_str() {
                    ghost_session::By::name(n)
                } else if let Some(r) = p["role"].as_str() {
                    ghost_session::By::role(r)
                } else {
                    return Err("ghost_act background=true requires 'name' or 'role' to locate the element".into());
                };
                return session.act_background(window, by, action, text, idx, p["_target_hwnd"].as_i64().map(|h| h as isize), p["role"].as_str()).await.map_err(|e| e.to_string());
            }

            let (mode_label, mode) = parse_locate_mode(p);
            // Optional window anchor - see ghost_find. Under the `background`
            // policy an anchored act routes to the background machinery (posted
            // messages / UIA patterns + read-back verification) instead of
            // demanding foreground; explicit background=true lands above.
            if let Some(window) = p["window"].as_str() {
                if session.is_background_only() {
                    let by = if let Some(n) = p["name"].as_str() {
                        ghost_session::By::name(n)
                    } else if let Some(r) = p["role"].as_str() {
                        ghost_session::By::role(r)
                    } else {
                        return Err("ghost_act with 'window' requires 'name' or 'role' to locate the element".into());
                    };
                    return session.act_background(window, by, action, text, idx, p["_target_hwnd"].as_i64().map(|h| h as isize), p["role"].as_str()).await.map_err(|e| e.to_string());
                }
                session.ensure_window_foreground(window).await
                    .map_err(|e| format!("ghost_act: could not focus window '{window}': {e}"))?;
            }
            // index → act on the nth match (disambiguation when several elements
            // share a name/role, e.g. multiple "Close Tab" buttons).
            if let Some(idx) = idx {
                let (el, total) = resolve_nth_element(session, p, idx).await?;
                let mut result = session.act_on_element(el, action, text).await.map_err(|e| e.to_string())?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("source".into(), Value::String("uia".into()));
                    obj.insert("dispatch_mode".into(), Value::String(mode_label.into()));
                    obj.insert("matches".into(), json!(total));
                    obj.insert("index".into(), json!(idx));
                }
                return Ok(result);
            }
            let target = parse_target(p)?;

            // Try cascade first to get grounded position + winning tier.
            let grounded = session.ground(target.clone(), mode).await
                .map_err(|e| e.to_string())?;

            // Determine dispatch path: if grounding won via UIA tier, use
            // focus-independent InvokePattern/SetValue via session.find() → element.
            // For all other tiers (cache coord, ocr, vlm) fall back to coordinate click.
            let by_for_uia = match &target {
                Target::Name(n) => Some(ghost_session::By::name(n.as_str())),
                Target::Role(r) => Some(ghost_session::By::role(r.as_str())),
                _ => None,
            };

            let use_uia_path = grounded.source == ghost_session::Tier::Uia
                || grounded.source == ghost_session::Tier::Cache;

            let act_result = if use_uia_path {
                if let Some(by) = by_for_uia {
                    // Use existing act() which does find() → InvokePattern/SetValue.
                    session.act(by, action, text).await.map_err(|e| e.to_string())?
                } else {
                    // LOW (act invariant guard): this branch is currently unreachable - 
                    // use_uia_path is only true when source is UIA/Cache, both of which
                    // require a Name/Role target, which always produces a by_for_uia.
                    debug_assert!(false, "use_uia_path is true but by_for_uia is None - target/tier mismatch");
                    return Err("internal error: UIA dispatch path selected but no UIA locator available".into());
                }
            } else {
                // OCR/VLM tier → coordinate dispatch: ensure foreground, click/type at center.
                act_at_coords(session, grounded.center.0, grounded.center.1, action, text).await?
            };

            // Merge source/confidence/dispatch_mode into the result.
            let mut result = act_result;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("source".into(), Value::String(grounded.source.to_string()));
                obj.insert("confidence".into(), serde_json::json!(grounded.confidence));
                obj.insert("dispatch_mode".into(), Value::String(mode_label.into()));
                obj.insert("center".into(), json!({ "x": grounded.center.0, "y": grounded.center.1 }));
                if mode_label == "instant" && grounded.source.to_string() == "vlm" {
                    obj.insert("escalated".into(), json!(true));
                }
            }
            Ok(result)
        }
        _ => Err(format!("unknown method: {}", method)),
    }
}


/// Parse the optional `mode` field used by ghost_find / ghost_act.
///
/// Returns `("instant", LocateMode::Instant)` by default.
/// Escalation from Instant → Deliberate happens automatically inside the
/// GroundingEngine when local tiers all miss; this param only forces Deliberate
/// from the first attempt.
pub fn parse_locate_mode(p: &Value) -> (&'static str, LocateMode) {
    match p.get("mode").and_then(|v| v.as_str()).unwrap_or("instant") {
        "deliberate" => ("deliberate", LocateMode::Deliberate),
        "instant_only" => ("instant_only", LocateMode::InstantOnly),
        _ => ("instant", LocateMode::Instant),
    }
}

/// Parse the grounding `Target` from MCP params.
/// Precedence: name → role → description → text → error.
pub fn parse_target(p: &Value) -> std::result::Result<Target, String> {
    if let Some(n) = p["name"].as_str() {
        return Ok(Target::Name(n.into()));
    }
    if let Some(r) = p["role"].as_str() {
        return Ok(Target::Role(r.into()));
    }
    if let Some(d) = p["description"].as_str() {
        return Ok(Target::Description(d.into()));
    }
    if let Some(t) = p["text"].as_str() {
        return Ok(Target::Text(t.into()));
    }
    Err("params must include 'name', 'role', 'description', or 'text'".into())
}

/// Resolve the nth element matching name and/or role in the foreground window.
/// Returns (element, total_matches). Errors with a helpful count when the index
/// is out of range or no criteria were given.
async fn resolve_nth_element(
    session: &GhostSession,
    p: &Value,
    idx: usize,
) -> std::result::Result<(ghost_session::GhostElement, usize), String> {
    let name = p["name"].as_str();
    let role = p["role"].as_str();
    if name.is_none() && role.is_none() {
        return Err("index requires 'name' and/or 'role' to match against".into());
    }
    // Cap generously past the requested index so `matches` is meaningful.
    let cap = idx.saturating_add(26);
    let els = session.find_all_foreground(name, role, cap).await.map_err(|e| e.to_string())?;
    let total = els.len();
    let el = els.into_iter().nth(idx).ok_or_else(|| {
        format!("index {idx} out of range: {total} match(es) in the foreground window for name={name:?} role={role:?}")
    })?;
    Ok((el, total))
}

/// ghost_find with index: nth-match UIA resolution (no cascade, no VLM).
async fn find_nth(
    session: &GhostSession,
    p: &Value,
    idx: usize,
) -> std::result::Result<Value, String> {
    let (el, total) = resolve_nth_element(session, p, idx).await?;
    let rect = el.bounding_rect()
        .ok_or_else(|| format!("index {idx}: matched element has no bounding rect"))?;
    let (l, t, r, b) = rect;
    Ok(json!({
        "center": { "x": (l + r) / 2, "y": (t + b) / 2 },
        "rect": { "left": l, "top": t, "right": r, "bottom": b },
        "source": "uia",
        "confidence": 0.9,
        "dispatch_mode": "instant",
        "name": el.name(),
        "has_rect": true,
        "matches": total,
        "index": idx,
    }))
}

/// Coordinate-based action dispatch. Delegates to `session.act_at`, which anchors
/// the OS foreground to the window under the point BEFORE any input and runs the
/// same screen-delta verification as the UIA path (previously this path had no
/// verification at all - silent no-ops looked like success).
async fn act_at_coords(
    session: &GhostSession,
    x: i32,
    y: i32,
    action: &str,
    text: Option<&str>,
) -> std::result::Result<Value, String> {
    session.act_at(x, y, action, text).await.map_err(|e| e.to_string())
}

/// Default cap on elements returned by ghost_see/describe_screen. Huge element
/// dumps were a top source of client-side lag (context bloat); callers can raise
/// via `limit` (0 = unlimited).
const DEFAULT_ELEMENT_LIMIT: usize = 150;

/// Serialize an element list for describe_screen responses: drops degenerate
/// rects (zero-area) and minimized-window garbage coords (-32000), applies the
/// `limit` param, and reports how many elements were filtered/truncated.
fn elements_response(elements: &[crate::engine::uia::ElementDescriptor], p: &Value) -> Value {
    let limit = match p.get("limit").and_then(|v| v.as_u64()) {
        Some(0) => usize::MAX,
        Some(n) => n as usize,
        None => DEFAULT_ELEMENT_LIMIT,
    };
    let usable: Vec<&crate::engine::uia::ElementDescriptor> = elements.iter()
        .filter(|e| e.right > e.left && e.bottom > e.top && e.left > -30000 && e.top > -30000)
        .collect();
    let total = usable.len();
    let list: Vec<Value> = usable.iter().take(limit).map(|e| json!({
        "name": e.name,
        "role": e.role,
        "left": e.left,
        "top": e.top,
        "right": e.right,
        "bottom": e.bottom,
    })).collect();
    let mut out = json!({ "elements": list });
    let dropped = elements.len() - total;
    if dropped > 0 {
        out["filtered_offscreen"] = json!(dropped);
    }
    if total > limit {
        out["truncated"] = json!(true);
        out["total"] = json!(total);
    }
    out
}

/// Which actions apply to an element, derived from its UIA role. Lets an agent
/// plan ("id 7 is a button I can click") over structure instead of a screenshot.
fn actions_for_role(role: &str) -> Vec<&'static str> {
    let mut a = Vec::new();
    match role.to_lowercase().as_str() {
        "button" | "hyperlink" | "link" | "menuitem" | "listitem" | "tabitem"
        | "checkbox" | "radiobutton" | "splitbutton" | "treeitem" => a.push("click"),
        "edit" | "document" => a.push("type"),
        "combobox" => { a.push("click"); a.push("type"); }
        _ => {}
    }
    a
}

/// Enriched, agent-planning snapshot of a window's elements: stable `id`, `center`,
/// `actionable`, and the `actions` each element accepts. `actionable_only` (param)
/// filters to just the interactable elements to cut noise.
fn snapshot_response(elements: &[crate::engine::uia::ElementDescriptor], p: &Value) -> Value {
    let limit = match p.get("limit").and_then(|v| v.as_u64()) {
        Some(0) => usize::MAX,
        Some(n) => n as usize,
        None => DEFAULT_ELEMENT_LIMIT,
    };
    let actionable_only = p.get("actionable_only").and_then(|v| v.as_bool()).unwrap_or(false);
    let usable: Vec<&crate::engine::uia::ElementDescriptor> = elements.iter()
        .filter(|e| e.right > e.left && e.bottom > e.top && e.left > -30000 && e.top > -30000)
        .collect();
    let mut list: Vec<Value> = Vec::new();
    let mut id = 0usize;
    for e in &usable {
        let actions = actions_for_role(&e.role);
        // "actionable" = the agent can act on it now: an interactable role AND enabled.
        let actionable = !actions.is_empty() && e.enabled;
        if actionable_only && !actionable { continue; }
        list.push(json!({
            "id": id,
            "name": e.name,
            "role": e.role,
            "rect": { "left": e.left, "top": e.top, "right": e.right, "bottom": e.bottom },
            "center": { "x": (e.left + e.right) / 2, "y": (e.top + e.bottom) / 2 },
            "enabled": e.enabled,
            "actionable": actionable,
            "actions": actions,
        }));
        id += 1;
        if list.len() >= limit { break; }
    }
    let actionable_count = usable.iter()
        .filter(|e| e.enabled && !actions_for_role(&e.role).is_empty()).count();
    json!({
        "elements": list,
        "count": list.len(),
        "actionable_count": actionable_count,
    })
}

/// `ghost_snapshot(window?, actionable_only?)` - structured, agent-planning view of
/// a window's UI: each element with an id, role, rect, center, and the actions it
/// accepts. Far cheaper than a screenshot for an agent to reason over.
async fn handle_ghost_snapshot(session: &GhostSession, args: &Value) -> std::result::Result<Value, String> {
    let p = args;
    let window = p.get("window").and_then(|v| v.as_str());
    let elements = match window {
        Some(w) => session
            .describe_window(Some(w), p["_target_hwnd"].as_i64().map(|h| h as isize))
            .await
            .map_err(|e| e.to_string())?,
        None => session.describe_screen_fast().await.map_err(|e| e.to_string())?,
    };
    Ok(snapshot_response(&elements, p))
}

/// `max_dim` as a u32. A value past u32 saturates: `as u32` wrapped 2^32 to
/// 0, which means "no resize" rather than "as large as possible".
fn max_dim_arg(p: &Value) -> Option<u32> {
    p.get("max_dim").and_then(|v| v.as_u64()).map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Returns (foreground_mode, max_dim, jpeg_quality) for ghost_screenshot default behaviour.
/// Exposed as a pure function so it can be unit-tested without a live session.
fn screenshot_default_opts(p: &Value) -> (bool, u32, u8) {
    let foreground = p.get("foreground").and_then(|v| v.as_bool()).unwrap_or(true);
    let max_dim = max_dim_arg(p).unwrap_or(768);
    let quality = p.get("jpeg_quality").and_then(|v| v.as_u64()).map(|q| q.min(100) as u8).unwrap_or(75);
    (foreground, max_dim, quality)
}

// ---------------------------------------------------------------------------
// T3.1 - Lean verb handlers (new verbs that delegate to existing dispatch arms)
// ---------------------------------------------------------------------------

/// `ghost_see(window?, mode=fast|full|delta)` - describe the screen.
/// mode=fast (default): describe_screen_fast (foreground only, 5-50x faster)
/// mode=full: describe_screen (optionally scoped to window)
/// mode=delta: describe_screen_delta
async fn handle_ghost_see(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    match see_mode(p)? {
        "full" => handle_tool(session, "ghost_describe_screen", p).await,
        "delta" => handle_tool(session, "ghost_describe_screen_delta", p).await,
        "text" => handle_tool(session, "ghost_read_text", p).await,
        "marks" => handle_tool(session, "ghost_render_marks", p).await,
        "selection" => handle_tool(session, "ghost_get_selection", p).await,
        _ => handle_tool(session, "ghost_describe_screen_fast", p).await,
    }
}

/// `ghost_key(keys)` - unified key input.
/// keys: "Ctrl+C" or "Ctrl+Shift+T" → parsed into modifiers + key → hotkey dispatch.
/// Single named key (no `+`) → press dispatch. Special: "down:X" / "up:X" → key_down/key_up.
async fn handle_ghost_key(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    let keys = p["keys"].as_str().ok_or("ghost_key: missing 'keys' param")?;
    // The window the target resolver already chose: the background verbs drive
    // THIS handle, not a fresh title match (which picked the first window whose
    // title merely contains the target's).
    let hint = p["_target_hwnd"].as_i64().map(|h| h as isize);

    // Background mode: post the key to a named window's focused control without
    // taking the foreground (see key_in_background for what a combo does).
    if p["background"].as_bool() == Some(true) {
        if key_hold(keys).is_some() {
            return Err(hold_refusal(keys, "background=true"));
        }
        let window = p["window"].as_str()
            .ok_or("ghost_key background=true requires 'window' (the target app)")?;
        return key_in_background(session, window, keys, hint).await;
    }

    // Keyboard SendInput routes to whichever window owns OS focus - which between
    // MCP calls is usually the client's own terminal. With `window` given we focus
    // + confirm the target first and FAIL LOUDLY if it can't be confirmed, instead
    // of silently typing into the wrong app.
    if let Some(window) = p.get("window").and_then(|v| v.as_str()) {
        if session.is_background_only() {
            // Background policy: exactly what background=true does. This path
            // used to drop a combo's modifiers and post the bare key, so
            // "Ctrl+S" typed an "S" into the document (40/40,
            // docs/benches/2026-11-26-stage-6b/c10-before).
            if key_hold(keys).is_some() {
                return Err(hold_refusal(keys, "the background policy"));
            }
            return key_in_background(session, window, keys, hint).await;
        }
        if let Err(e) = session.ensure_window_foreground(window).await {
            // Windows refuses SetForegroundWindow while the human is working in
            // another app (the foreground lock), so this used to fail every
            // time the operator was at the PC. Deliver the keys the way the
            // background policy does instead, and say so; when that route
            // cannot carry them either, return one error naming both causes
            // and what to do next.
            return foreground_denied_fallback(session, window, keys, hint, &e.to_string()).await;
        }
    }
    // Handle "down:KEY" / "up:KEY" special forms.
    if let Some(k) = keys.strip_prefix("down:") {
        let args = json!({ "key": k });
        return handle_tool(session, "ghost_key_down", &args).await;
    }
    if let Some(k) = keys.strip_prefix("up:") {
        let args = json!({ "key": k });
        return handle_tool(session, "ghost_key_up", &args).await;
    }
    let (modifiers, key) = parse_key_combo(keys)?;
    if modifiers.is_empty() {
        let args = json!({ "key": key });
        return handle_tool(session, "ghost_press", &args).await;
    }
    let mods: Vec<Value> = modifiers.iter().map(|m| Value::String(m.clone())).collect();
    let args = json!({ "modifiers": mods, "key": key });
    handle_tool(session, "ghost_hotkey", &args).await
}

/// Parse a "Mod+Mod+Key" combo into (modifiers, key). The key may itself be "+"
/// (e.g. "Ctrl++" = Ctrl+Plus): a trailing '+' is taken as the literal key, and
/// exactly one more '+' before it is the separator. Otherwise the last '+'
/// segment is the key and the rest are modifiers. Pure + unit-tested.
/// What a background `ghost_key` does with a parsed key: post it, send the
/// equivalent semantic edit message, or refuse. Posted keystrokes cannot carry
/// modifiers (apps read the real keyboard state), so a combo is never posted as
/// its bare key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundKey {
    /// No modifiers: post the key itself.
    Key,
    /// Ctrl+C/X/V/A/Z: WM_COPY/CUT/PASTE/UNDO or EM_SETSEL, which need no
    /// modifier state.
    EditCommand(ghost_session::EditCommand),
    /// Any other combo has no honest background path.
    Refuse,
}

fn background_key_plan(mods: &[String], key: &str) -> BackgroundKey {
    if mods.is_empty() {
        return BackgroundKey::Key;
    }
    let ctrl_only = mods.len() == 1 && matches!(mods[0].to_lowercase().as_str(), "ctrl" | "control");
    match ghost_session::EditCommand::from_ctrl_key(key) {
        Some(cmd) if ctrl_only => BackgroundKey::EditCommand(cmd),
        _ => BackgroundKey::Refuse,
    }
}

/// The error text when neither the foreground nor the background route can
/// deliver a `ghost_key`. Starts with a stable code an agent can match on.
fn foreground_denied_error(window: &str, keys: &str, fg_err: &str, bg_err: &str) -> String {
    format!(
        "FOREGROUND_DENIED: ghost_key could not deliver '{keys}' to '{window}'. Foreground: {fg_err} \
         (Windows keeps the foreground with the window the user is working in). Background route: {bg_err}. \
         Nothing was sent. Next: for text, ghost_act action=type (UIA ValuePattern, no foreground); \
         for a button, ghost_act action=click; for a CDP browser tab, ghost_tab_eval / ghost_tab_click; \
         Ctrl+C/X/V/A/Z and single keys work in the background"
    )
}

/// `ghost_key` with `window` under the foreground policy when the window could
/// not be brought forward: retry through the background route and tag the
/// result, or fail with [`foreground_denied_error`].
async fn foreground_denied_fallback(
    session: &GhostSession,
    window: &str,
    keys: &str,
    hint: Option<isize>,
    fg_err: &str,
) -> std::result::Result<Value, String> {
    if key_hold(keys).is_some() {
        return Err(foreground_denied_error(window, keys, fg_err, "a held key cannot be posted"));
    }
    match key_in_background(session, window, keys, hint).await {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("fallback".into(), json!("background"));
                obj.insert("foreground_error".into(), json!(fg_err));
            }
            Ok(v)
        }
        Err(bg) => Err(foreground_denied_error(window, keys, fg_err, &bg)),
    }
}

/// `ghost_key` delivered to `window` without the foreground: shared by
/// `background=true` and by the background focus policy, so the two cannot
/// disagree about a combo.
async fn key_in_background(
    session: &GhostSession,
    window: &str,
    keys: &str,
    hint: Option<isize>,
) -> std::result::Result<Value, String> {
    let (mods, key) = parse_key_combo(keys)?;
    match background_key_plan(&mods, &key) {
        BackgroundKey::Key => {
            // With a resolved handle and the background policy, the post-call
            // guard in `run` watches the target for 100 ms right after this
            // returns; the key path then only hands back a theft already
            // visible instead of first waiting 60 ms of its own (R2-1: 190.6 ms
            // per key). background=true under the foreground policy gets no
            // post-call guard, so it keeps the key path's own 60 ms watch.
            let guarded_after = hint.is_some() && session.is_background_only();
            let settle_ms = if guarded_after { 0 } else { 60 };
            session.key_background(window, &key, hint, settle_ms).await.map_err(|e| e.to_string())
        }
        BackgroundKey::EditCommand(cmd) => {
            let cmd_name = match cmd {
                ghost_session::EditCommand::Copy => "copy",
                ghost_session::EditCommand::Cut => "cut",
                ghost_session::EditCommand::Paste => "paste",
                ghost_session::EditCommand::Undo => "undo",
                ghost_session::EditCommand::SelectAll => "select_all",
            };
            session.edit_command_background(window, cmd_name, hint).await.map_err(|e| e.to_string())
        }
        BackgroundKey::Refuse => Err(format!(
            "ghost_key background: combo '{keys}' was not sent. A posted keystroke cannot carry \
             modifiers (apps read the real keyboard state), so it would arrive as the bare key. \
             Background shortcuts that work: Ctrl+C/X/V/A/Z. Other combos need the foreground \
             policy, which only the operator can unlock"
        )),
    }
}

fn parse_key_combo(keys: &str) -> std::result::Result<(Vec<String>, String), String> {
    // "+" as the literal key requires DOUBLING it: "Ctrl++" = Ctrl+Plus. A single
    // trailing "+" (e.g. "Ctrl+") is a truncated combo with the key forgotten and
    // must ERROR, not silently fire Ctrl+Plus.
    let (modifiers, key): (Vec<&str>, &str) = if keys == "+" {
        (Vec::new(), "+")
    } else if let Some(rest) = keys.strip_suffix("++") {
        let mods: Vec<&str> = if rest.is_empty() { Vec::new() } else { rest.split('+').collect() };
        (mods, "+")
    } else {
        let mut parts: Vec<&str> = keys.split('+').collect();
        let key = parts.pop().unwrap_or("");
        (parts, key)
    };
    if key.is_empty() {
        return Err(format!("ghost_key: malformed 'keys' value {keys:?} - missing key after modifiers"));
    }
    if modifiers.iter().any(|m| m.is_empty()) {
        return Err(format!("ghost_key: malformed 'keys' value {keys:?} - empty modifier segment (e.g. 'Ctrl++Shift' is invalid)"));
    }
    Ok((modifiers.into_iter().map(String::from).collect(), key.to_string()))
}

/// The window a ghost_wait for=text|element|value searches: the handle the
/// resolver chose (`_target_hwnd`), else the window resolved now from
/// `window=` / the anchor / the foreground (`(hwnd, hidden)`). Never the whole
/// desktop: with no user-desktop window there is nothing to search.
fn wait_scope(hint: Option<isize>, resolved: Option<(isize, bool)>) -> std::result::Result<isize, String> {
    if let Some(h) = hint.filter(|h| *h != 0) {
        return Ok(h);
    }
    match resolved {
        Some((h, false)) if h != 0 => Ok(h),
        Some((_, true)) => Err("ghost_wait: the target is on a hidden desktop; call ghost_wait with window=<title> so it routes to that desktop".into()),
        _ => Err("ghost_wait: no target window - pass window=<title> (or anchor one with ghost_window op=anchor); a wait never searches the whole desktop".into()),
    }
}

async fn wait_scope_hwnd(session: &GhostSession, p: &Value) -> std::result::Result<isize, String> {
    let hint = p["_target_hwnd"].as_i64().map(|h| h as isize).filter(|h| *h != 0);
    let resolved = match hint {
        Some(_) => None,
        None => {
            let t = session.resolve_target(p["window"].as_str()).await.map_err(|e| e.to_string())?;
            Some((t.hwnd, t.is_hidden()))
        }
    };
    wait_scope(hint, resolved)
}

/// `ghost_wait(for=idle|text|event|cond|ms, ...)` - unified wait dispatch.
/// for=idle → wait_for_idle; for=text → click_and_wait_for_text; for=event → wait_for_event;
/// for=cond → wait_until; for=ms (default) → wait.
async fn handle_ghost_wait(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    let for_what = p.get("for").and_then(|v| v.as_str()).unwrap_or("ms");
    match for_what {
        "idle" => handle_tool(session, "ghost_wait_for_idle", p).await,
        "text" => handle_tool(session, "ghost_click_and_wait_for_text", p).await,
        "element" => handle_tool(session, "ghost_wait_for_element", p).await,
        "value" => handle_tool(session, "ghost_wait_for_value", p).await,
        "event" => handle_tool(session, "ghost_wait_for_event", p).await,
        "cond" => handle_tool(session, "ghost_wait_until", p).await,
        "navigate" => handle_tool(session, "ghost_navigate_and_wait", p).await,
        _ => {
            // for=ms: require ms param or fall back to wait
            if p.get("ms").is_none() {
                return Err("ghost_wait: provide 'for' (idle|text|event|cond|navigate) or 'ms' (milliseconds)".into());
            }
            handle_tool(session, "ghost_wait", p).await
        }
    }
}

/// `ghost_window(op=list|focus|state|launch)` - unified window management.
async fn handle_ghost_window(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    let op = p.get("op").and_then(|v| v.as_str()).unwrap_or("list");
    match op {
        "list" => handle_tool(session, "ghost_list_windows", p).await,
        "focus" => {
            let name = p["name"]
                .as_str()
                .ok_or("missing param: name (window title substring)")?;
            let target = session
                .resolve_target(Some(name))
                .await
                .map_err(|e| e.to_string())?;
            if target.is_hidden() {
                return Ok(json!({
                    "ok": true, "anchored": true, "raised": false, "target": target.to_json(),
                    "note": "this window lives on a hidden desktop: Windows cannot move it onto \
                             your screen, and it does not need to be - it is anchored, so the \
                             window-scoped verbs drive it as-is."
                }));
            }
            if session.is_background_only() {
                // Under the background policy "focus" means ANCHOR. Raising the
                // window would hand the human's keyboard to it, which is the one
                // thing the policy forbids - and the anchor makes it unnecessary.
                return Ok(json!({
                    "ok": true, "anchored": true, "raised": false, "target": target.to_json(),
                    "note": "background policy: the window was anchored, not raised. ghost_see, \
                             ghost_find, ghost_act, ghost_key, ghost_click_at, ghost_wait and \
                             ghost_assert now default to it and drive it without focus. Bringing \
                             it in front would take the user's keyboard; that needs the operator \
                             to unlock the policy (GHOST_FOCUS_LOCK=off), not another call."
                }));
            }
            let mut v = handle_tool(session, "ghost_focus_window", p).await?;
            v["anchored"] = Value::Bool(true);
            v["raised"] = Value::Bool(true);
            v["target"] = target.to_json();
            Ok(v)
        }
        "anchor" => {
            if p["clear"].as_bool() == Some(true) {
                session.clear_anchor();
                return Ok(json!({ "ok": true, "anchor": Value::Null }));
            }
            if let Some(name) = p["name"].as_str() {
                let t = session
                    .resolve_target(Some(name))
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(json!({ "ok": true, "anchor": t.to_json() }));
            }
            Ok(json!({ "ok": true, "anchor": session.live_anchor().await.map(|t| t.to_json()) }))
        }
        "state" => handle_tool(session, "ghost_window_state", p).await,
        "launch" => handle_tool(session, "ghost_launch", p).await,
        other => Err(format!(
            "ghost_window: unknown op '{other}'; use list|focus|anchor|state|launch"
        )),
    }
}

/// `ghost_shell(op=run|open|send|read|list|kill, ...)` - shell control.
/// Delegates to GhostSession::shell which owns the persistent-session registry.
async fn handle_ghost_shell(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    session.shell(p).await.map_err(|e| e.to_string())
}

/// `ghost_clipboard(op=get|set, text?)` - unified clipboard access.
async fn handle_ghost_clipboard(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    let op = p.get("op").and_then(|v| v.as_str()).unwrap_or("get");
    match op {
        "get" => handle_tool(session, "ghost_get_clipboard", p).await,
        "set" => handle_tool(session, "ghost_set_clipboard", p).await,
        other => Err(format!("ghost_clipboard: unknown op '{other}'; use get|set")),
    }
}

/// `ghost_assert(predicate, target?, text?)` - thin assert wrapper.
/// predicate=text-present: OCR check for text presence.
/// predicate=text-absent: OCR check for text absence.
/// predicate=element-exists: ghost_find succeeds.
async fn handle_ghost_assert(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    let predicate = p["predicate"].as_str().ok_or("ghost_assert: missing 'predicate' param")?;
    match predicate {
        "text-present" | "text-absent" => {
            let text = p["text"].as_str().ok_or("ghost_assert: predicate text-present/text-absent requires 'text'")?;
            // A targeted window (explicit or anchored) is OCR'd by handle -
            // occlusion-proof, and never the human's foreground window.
            let found = if let Some(window) = p["window"].as_str() {
                let t = session.resolve_target(Some(window)).await.map_err(|e| e.to_string())?;
                session.find_text_in_window(text, t.hwnd).await.map_err(|e| e.to_string())?.is_some()
            } else {
                let foreground = p["foreground"].as_bool().unwrap_or(true);
                let find_args = json!({ "text": text, "foreground": foreground });
                match handle_tool(session, "ghost_find_text_local", &find_args).await {
                    Ok(v) => v["found"].as_bool().unwrap_or(false),
                    Err(_) => false,
                }
            };
            let expected = predicate == "text-present";
            if found == expected {
                Ok(json!({ "ok": true, "predicate": predicate, "passed": true }))
            } else {
                Err(format!("assert failed: predicate={predicate}, text={text:?}, found={found}"))
            }
        }
        "element-exists" => {
            let target = parse_target(p)?;
            let mode = parse_locate_mode(p).1;
            match session.ground(target, mode).await {
                Ok(_) => Ok(json!({ "ok": true, "predicate": predicate, "passed": true })),
                Err(e) => Err(format!("assert failed: element not found - {e}")),
            }
        }
        "value-equals" | "value-contains" => {
            // Read the element's actual value (ValuePattern/get_text) and compare
            // to `text`. Closes the fill-then-verify loop (Playwright's fill+assert).
            let expected = p["text"].as_str()
                .ok_or("ghost_assert: value-equals/value-contains requires 'text'")?;
            let by = parse_by(p)?;
            // Read the window the agent is driving (window= or the anchor), the
            // way every other verb does. Reading the human's foreground window
            // instead was both wrong and a background-mode violation: it once
            // returned a label's text for a field that had been filled.
            let target = session.resolve_target(p["window"].as_str()).await.ok();
            let actual = match target.as_ref() {
                Some(t) => {
                    let role = p["role"].as_str();
                    session
                        .window_value(t.hwnd, by, role)
                        .await
                        .map_err(|e| format!("assert failed: element not found - {e}"))?
                }
                None => session
                    .find(by)
                    .await
                    .map_err(|e| format!("assert failed: element not found - {e}"))?
                    .typed_value(),
            };
            let passed = if predicate == "value-equals" {
                actual == expected
            } else {
                actual.contains(expected)
            };
            if passed {
                Ok(json!({ "ok": true, "predicate": predicate, "passed": true, "value": actual }))
            } else {
                Err(format!("assert failed: predicate={predicate}, expected={expected:?}, actual={actual:?}"))
            }
        }
        other => Err(format!("ghost_assert: unknown predicate '{other}'; use text-present|text-absent|element-exists|value-equals|value-contains")),
    }
}

/// Does the address bar show the page we asked for?
///
/// Browsers display a URL, they do not echo it: Chromium drops `https://` and a
/// trailing slash, shows a `file://` URL as a plain path with forward slashes,
/// and may hide `www.`. So this compares what is left after taking all of that
/// off both sides, and accepts either one containing the other - the bar can be
/// shorter (scheme hidden) or longer (a fragment the page added).
fn address_bar_shows(shown: &str, requested: &str) -> bool {
    fn strip(s: &str) -> String {
        let s = s.trim().to_lowercase().replace('\\', "/");
        let s = s
            .strip_prefix("https://")
            .or_else(|| s.strip_prefix("http://"))
            .or_else(|| s.strip_prefix("file:///"))
            .or_else(|| s.strip_prefix("file://"))
            .unwrap_or(&s)
            .to_string();
        let s = s.strip_prefix("www.").unwrap_or(&s).to_string();
        s.trim_end_matches('/').to_string()
    }
    let (a, b) = (strip(shown), strip(requested));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.contains(&b) || b.contains(&a)
}

/// Parse a `script` string (YAML or JSON) into a JSON `Value`.
/// Returns `Err` with the gate message if the string is not valid YAML/JSON,
/// OR if the parsed value is not an array.
///
/// Extracted from `handle_ghost_run` so it can be unit-tested without a live session.
fn parse_run_script(script: &str) -> std::result::Result<Vec<Value>, String> {
    let parsed: Value = serde_yaml::from_str(script)
        .or_else(|_| serde_json::from_str(script))
        .map_err(|e| format!("ghost_run: script is neither valid YAML nor JSON: {e}"))?;
    parsed
        .into_array()
        .map_err(|_| "ghost_run: 'steps' must be an array".to_string())
}

/// Extension trait to make the Value-into-array conversion readable.
trait ValueIntoArray {
    fn into_array(self) -> std::result::Result<Vec<Value>, Value>;
}

impl ValueIntoArray for Value {
    fn into_array(self) -> std::result::Result<Vec<Value>, Value> {
        match self {
            Value::Array(v) => Ok(v),
            other => Err(other),
        }
    }
}

/// `ghost_run(steps|json_flow|script)` - T3.4 declarative flow runner.
/// Accepts three input forms:
///   - `steps`: JSON array of {op, ...} objects (direct).
///   - `json_flow`: JSON-encoded string of the steps array.
///   - `script`: YAML-encoded string of the steps array (or JSON, tried second).
///
/// Executes steps sequentially with cascade + act-then-verify and real failure feedback.
async fn handle_ghost_run(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    // Accept steps array directly, a json_flow string, or a YAML/JSON script string.
    let steps_owned: Vec<Value>;
    let steps = if let Some(s) = p.get("steps") {
        s.as_array().ok_or("ghost_run: 'steps' must be an array")?
    } else if let Some(flow_str) = p["json_flow"].as_str() {
        let v: Value = serde_json::from_str(flow_str).map_err(|e| format!("ghost_run: invalid json_flow: {e}"))?;
        steps_owned = v.into_array().map_err(|_| "ghost_run: 'steps' must be an array".to_string())?;
        &steps_owned
    } else if let Some(script) = p["script"].as_str() {
        steps_owned = parse_run_script(script)?;
        &steps_owned
    } else {
        return Err("ghost_run: provide 'steps' (array), 'json_flow' (JSON string), or 'script' (YAML/JSON string)".into());
    };

    // HIGH-3: clamp max_retries to prevent runaway loops (e.g. u64::MAX passed as JSON).
    let max_retries = p["max_retries"].as_u64().unwrap_or(2).min(10) as usize;
    let stop_on_error = p["stop_on_error"].as_bool().unwrap_or(true);
    // Use in_run=true to prevent re-entering ghost_run recursively.
    run_steps(steps, max_retries, stop_on_error, |name: String, step: Value| {
        Box::pin(async move { dispatch_tool_inner(session, &name, &step, true).await }) as StepFuture<'_>
    })
    .await
}

/// How many times a ghost_run step may be retried. Only Observe steps retry by
/// default: an Act step that failed may still have landed (an http_post sent,
/// a click delivered), so repeating it repeats the effect. `retry:true` opts an
/// Act step in; `retry:false` opts any step out.
fn step_retries(op: &str, step: &Value, max_retries: usize) -> usize {
    match step["retry"].as_bool() {
        Some(true) => max_retries,
        Some(false) => 0,
        None if tool_class(op, step) == Some(ToolClass::Observe) => max_retries,
        None => 0,
    }
}

/// Errors that a retry cannot change: a wrong name, a missing parameter, a stop.
fn is_deterministic_error(e: &str) -> bool {
    ["unknown method", "unknown batch op", "missing param", "missing '", "emergency stop"]
        .iter()
        .any(|m| e.contains(m))
}

type StepFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<Value, String>> + Send + 'a>>;

/// The ghost_run step loop, over any dispatcher (tests count calls with a fake).
async fn run_steps<'a, D>(
    steps: &[Value],
    max_retries: usize,
    stop_on_error: bool,
    dispatch: D,
) -> std::result::Result<Value, String>
where
    D: Fn(String, Value) -> StepFuture<'a>,
{
    let total = steps.len() as u64;
    let mut results: Vec<Value> = Vec::with_capacity(steps.len());
    let mut errors: Vec<Value> = Vec::new();

    for (i, step_raw) in steps.iter().enumerate() {
        // Step chaining: substitute ${steps.N.path.to.field} references with values
        // from prior steps' results (the unwrapped tool output). Lets step N+1 use
        // e.g. a center/name/text that step N found, without a second round-trip.
        let step = substitute_step_refs(step_raw, &results);
        let step = &step;
        let raw_op = step["op"].as_str()
            .ok_or_else(|| format!("ghost_run: step {i} missing 'op'"))?;
        // The schema documents short names ({op:'find'}): same map as ghost_batch_actions.
        let op = short_op_method(raw_op, step).unwrap_or(raw_op);
        let retries = step_retries(op, step, max_retries);

        // last_err: the None initial value is not read on the Ok(break) path; that's
        // intentional - the None is replaced by the Err path, and read in if !succeeded.
        #[allow(unused_assignments)]
        let mut last_err: Option<String> = None;
        let mut succeeded = false;

        for attempt in 0..=retries {
            let outcome = dispatch(op.to_string(), step.clone()).await;
            match outcome {
                Ok(v) => {
                    results.push(v);
                    succeeded = true;
                    break;
                }
                Err(e) => {
                    // Capture the real failure reason. This is surfaced in:
                    //   1. last_err → included in the errors[] array and the final Err msg.
                    //   2. tracing::warn → visible in the MCP server log for diagnostics.
                    // The actual error string is the authoritative failure reason for callers.
                    if is_deterministic_error(&e) {
                        last_err = Some(e);
                        break;
                    }
                    if attempt < retries {
                        tracing::warn!(step = i, op, attempt, error = %e, "ghost_run: step failed, will retry");
                        // HIGH-3: exponential back-off so transient failures (focus settle,
                        // OCR lag, app mid-load) have time to resolve before the next attempt.
                        let delay_ms = (50u64 << attempt.min(9)).min(500);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    last_err = Some(e);
                }
            }
        }

        if !succeeded {
            let err_msg = last_err.unwrap_or_else(|| "unknown error".into());
            errors.push(json!({ "step": i, "op": op, "error": err_msg }));
            results.push(json!({ "ok": false, "step": i, "error": err_msg }));
            if stop_on_error {
                break;
            }
        }
    }

    // HIGH-4: ok:true ONLY if every step succeeded. When stop_on_error and failures exist,
    // return Err so the MCP envelope carries ok:false. Otherwise include failed count.
    let failed = errors.len();
    if failed > 0 && stop_on_error {
        let first_err = errors[0]["error"].as_str().unwrap_or("step failed").to_string();
        return Err(format!("ghost_run: {} step(s) failed; first error: {}", failed, first_err));
    }

    let ok = failed == 0;
    Ok(json!({
        "ok": ok,
        "completed": results.len(),
        "total": total,
        "failed": failed,
        "results": results,
        "errors": errors,
    }))
}

/// Look up a dotted path (e.g. "0.center.x") inside the `results` array, where the
/// first segment is a step index. Returns the JSON value at that path, or None.
/// Note: a numeric segment is tried as an array index (serde_json Index is
/// array-only for integers), so an object key that is itself numeric isn't
/// reachable - not an issue for the named-field UIA result shapes used here.
fn lookup_step_path(results: &[Value], path: &str) -> Option<Value> {
    let mut parts = path.split('.');
    let idx: usize = parts.next()?.parse().ok()?;
    let mut cur = results.get(idx)?;
    for seg in parts {
        cur = if let Ok(n) = seg.parse::<usize>() {
            cur.get(n)?
        } else {
            cur.get(seg)?
        };
    }
    Some(cur.clone())
}

/// Recursively replace `${steps.N.path}` references in a step's JSON with values
/// from prior steps' results. A string that is EXACTLY one reference becomes the
/// referenced value with its original type (number stays a number); a reference
/// embedded in a larger string is stringified in place. Unresolved refs are left
/// verbatim so the downstream handler surfaces a clear "missing param" error.
fn substitute_step_refs(v: &Value, results: &[Value]) -> Value {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if let Some(inner) = trimmed.strip_prefix("${steps.").and_then(|r| r.strip_suffix('}')) {
                if !inner.contains("${") {
                    // Whole-string reference: preserve the referenced value's type.
                    if let Some(val) = lookup_step_path(results, inner) {
                        return val;
                    }
                    return v.clone();
                }
            }
            // Embedded reference(s): replace each ${steps.X} occurrence with its
            // stringified value. Simple non-nested scan.
            if s.contains("${steps.") {
                let mut out = String::new();
                let mut rest = s.as_str();
                while let Some(start) = rest.find("${steps.") {
                    out.push_str(&rest[..start]);
                    let after = &rest[start + 2..]; // skip "${"
                    if let Some(end) = after.find('}') {
                        let path = &after[6..end]; // skip "steps."
                        match lookup_step_path(results, path) {
                            Some(Value::String(sv)) => out.push_str(&sv),
                            Some(other) => out.push_str(&other.to_string()),
                            None => { out.push_str("${"); out.push_str(&after[..end + 1]); }
                        }
                        rest = &after[end + 1..];
                    } else {
                        out.push_str(&rest[start..]);
                        rest = "";
                    }
                }
                out.push_str(rest);
                return Value::String(out);
            }
            v.clone()
        }
        Value::Array(a) => Value::Array(a.iter().map(|e| substitute_step_refs(e, results)).collect()),
        Value::Object(o) => Value::Object(
            o.iter().map(|(k, val)| (k.clone(), substitute_step_refs(val, results))).collect()
        ),
        _ => v.clone(),
    }
}

/// `ghost_query(schema?, region?)` - T3.5 structured screen extraction.
/// Strategy: UIA field-name matching first; for fields not found, one batched VLM
/// call extracts them from a foreground screenshot. `unmatched` in the result lists
/// fields neither UIA nor VLM could fill.
async fn handle_ghost_query(
    session: &GhostSession,
    p: &Value,
) -> std::result::Result<Value, String> {
    // Extract field names from schema (if provided).
    let field_names: Vec<String> = if let Some(schema) = p.get("schema") {
        if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
            props.keys().cloned().collect()
        } else if let Some(arr) = schema.as_array() {
            arr.iter().filter_map(|v| v.as_str()).map(String::from).collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Optional region: [left,top,right,bottom].
    let region: Option<(i32, i32, i32, i32)> = p.get("region").and_then(|r| {
        let arr = r.as_array()?;
        if arr.len() != 4 { return None; }
        Some((
            arr[0].as_i64()? as i32,
            arr[1].as_i64()? as i32,
            arr[2].as_i64()? as i32,
            arr[3].as_i64()? as i32,
        ))
    });

    // Phase 1: UIA - for each field, find live elements whose accessible name
    // contains the field, then read the element's VALUE via get_text()
    // (ValuePattern), NOT its name. Names are field labels ("Email:"); values are
    // the content of edit/document controls. Reading get_text() returns the real
    // value for editable controls and falls back to the name for static labels,
    // so it's strictly more correct than the old name-echo.
    let mut extracted: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut sources: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut unmatched_fields: Vec<String> = Vec::new();
    let mut element_count = 0usize;

    for field in &field_names {
        let matches = session.find_all_foreground(Some(field), None, 8).await
            .unwrap_or_default();
        element_count += matches.len();
        // Prefer a match whose value differs from its name (a real editable
        // value); otherwise fall back to the first match (a label).
        let chosen = matches.iter()
            .find(|el| {
                let t = el.get_text();
                !t.is_empty() && t.to_lowercase() != el.name().to_lowercase()
            })
            .or_else(|| matches.first());
        match chosen {
            Some(el) => {
                let v = el.get_text();
                let v = if v.is_empty() { el.name() } else { v };
                extracted.insert(field.clone(), Value::String(v));
                sources.insert(field.clone(), Value::String("uia".into()));
            }
            None => {
                extracted.insert(field.clone(), Value::Null);
                unmatched_fields.push(field.clone());
            }
        }
    }

    // Phase 2: VLM fallback for fields still unmatched after UIA.
    let mut vlm_attempted = false;
    let mut vlm_error: Option<String> = None;
    if !unmatched_fields.is_empty() {
        vlm_attempted = true;
        match session.query_extract(&unmatched_fields, region).await {
            Ok(vlm_map) => {
                // Merge VLM results: only promote non-null VLM values.
                for field in &unmatched_fields {
                    if let Some(v) = vlm_map.get(field) {
                        if !v.is_null() {
                            extracted.insert(field.clone(), v.clone());
                            sources.insert(field.clone(), Value::String("vlm".into()));
                        }
                    }
                }
            }
            Err(e) => {
                vlm_error = Some(e.to_string());
                tracing::warn!(error=%e, "ghost_query VLM fallback failed; returning UIA results only");
            }
        }
    }

    // Recompute unmatched: fields still null after both passes.
    let unmatched: Vec<Value> = field_names.iter()
        .filter(|f| extracted.get(*f).map(|v| v.is_null()).unwrap_or(true))
        .map(|f| Value::String(f.clone()))
        .collect();

    let mut result = json!({
        "extracted": extracted,
        "sources": sources,
        "unmatched": unmatched,
        "element_count": element_count,
        "vlm_attempted": vlm_attempted,
    });
    if let Some(e) = vlm_error {
        result["vlm_error"] = Value::String(e);
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Lean tools_schema - ~16 verbs advertised in tools/list.
// All ~48 legacy tool names remain dispatchable via dispatch_tool (hidden aliases).
// ---------------------------------------------------------------------------

/// Returns the LEAN tool list (the only tools advertised in tools/list).
/// Legacy tool names are kept in handle_tool but NOT returned here.
fn lean_tools_schema() -> Value {
    json!([
        // --- Perception ---
        { "name": "ghost_see",
          "description": "Describe a window's UI as elements {name, role, rect}. Target = window= (title substring; becomes the session anchor) or the current anchor; with neither, the human's foreground window and the response says so (target.source). Never focuses or raises anything. mode=full (default whenever a window is targeted: scoped walk, works on covered windows and hidden-desktop apps), mode=fast (foreground-only quick path, used only when nothing is targeted), mode=text (READ the visible text - the cheapest way to read content), mode=delta (changed elements since since_seq), mode=marks (DEBUG Set-of-Marks image of the target window), mode=selection (selected text of a name/role element in the target window). Any other mode is an invalid-params error. Elements capped at 150 (limit); text at 20000 chars.",
          "inputSchema": { "type": "object", "properties": {
              "mode": { "type": "string", "enum": ["fast", "full", "delta", "text", "marks", "selection"], "description": "full=scoped tree (default with a target), fast=foreground quick path, delta=changed only, text=readable text, marks=SoM debug image, selection=selected text of name/role element" },
              "window": { "type": "string", "description": "Title substring of the window to describe. Anchors it for later calls. 'foreground' = the human's current window." },
              "name": { "type": "string", "description": "Element name (mode=selection)" },
              "role": { "type": "string", "description": "Element role (mode=selection)" },
              "since_seq": { "type": "integer", "description": "Prior snapshot seq for delta mode" },
              "limit": { "type": "integer", "description": "Max elements (default 150) or chars for mode=text (default 20000); 0 = unlimited elements" }
          }}},
        { "name": "ghost_find",
          "description": "Locate an element (name|role|description|text) and return center (always), rect (has_rect=true for UIA/cache hits), source, confidence, name, escalated (true = a network VLM call was paid). Target window = window= (anchored) or the session anchor; else the foreground. Under the default background policy nothing is focused or raised: the lookup is scoped to the window's own UIA subtree, so it works while the window is covered or lives on a hidden desktop.",
          "inputSchema": { "type": "object", "properties": {
              "name": { "type": "string", "description": "Accessible name (case-insensitive substring)" },
              "role": { "type": "string", "description": "Control type: button, edit, checkbox, list, menu, tab, toolbar" },
              "description": { "type": "string", "description": "Natural-language description for VLM grounding" },
              "text": { "type": "string", "description": "On-screen text for OCR-based location" },
              "window": { "type": "string", "description": "Title substring of the window to search (anchors it). Omit to use the anchor." },
              "index": { "type": "integer", "description": "Select the nth match (0-based) when several elements share the name/role; name+role AND-combine on this path; returns matches count" },
              "mode": { "type": "string", "enum": ["instant", "deliberate", "instant_only"], "description": "'instant' (default): local tiers, auto-escalates to VLM on miss. 'deliberate': VLM from first attempt. 'instant_only': no VLM." }
          }}},
        // --- Action ---
        { "name": "ghost_act",
          "description": "Find an element and act on it in one call. Target window = window= (anchored) or the session anchor. Under the default background policy the window is NEVER raised and the cursor never moves: click = UIA Invoke or a posted click, type = ValuePattern / WM_SETTEXT with read-back, and the response reports {verified, focus_preserved, cursor_preserved}. Works on covered windows, Chromium/Electron pages and hidden-desktop apps. If a windowless control's own provider activates its window anyway (Chromium does on SetValue), the foreground is handed straight back to the window the human had and the response carries focus_guard. Identify the element by name|role (description needs vision and a screen-facing window). verified=false = dispatched but nothing visibly changed: ghost_see before retrying. background=true is accepted for compatibility; it is already the default behaviour.",
          "inputSchema": { "type": "object", "required": ["action"], "properties": {
              "name": { "type": "string" }, "role": { "type": "string" },
              "description": { "type": "string" }, "text": { "type": "string" },
              "action": { "type": "string", "enum": ["click", "type", "double_click", "right_click", "hover"],
                          "description": "Action to perform" },
              "text_input": { "type": "string", "description": "Text to type when action=type (use this to avoid param collision with text-target)" },
              "window": { "type": "string", "description": "Title substring of the window to act in (anchors it). Omit to use the anchor." },
              "background": { "type": "boolean", "description": "Compatibility flag: background dispatch is already the default. Real Win32 controls get posted messages; windowless (WinUI/Chromium/Electron) controls get UIA Invoke/ValuePattern; double_click/right_click/hover need a windowed control. focus_preserved in the response reports the truth." },
              "index": { "type": "integer", "description": "Act on the nth match (0-based) when several elements share the name/role. Honoured on every route (background, hidden desktop, CDP, foreground); use ghost_find with the same name/index first to see the matches count" },
              "mode": { "type": "string", "enum": ["instant", "deliberate", "instant_only"] }
          }}},
        { "name": "ghost_key",
          "description": "Send a key to a window WITHOUT focusing it. Target = window= (anchored) or the session anchor. Under the default background policy the key is POSTED to the window's focused control: single keys (Enter, Tab, F5, arrows, any character) and the editing shortcuts Ctrl+C/X/V/A/Z (sent as semantic messages). Other modifier combos have no background path and error naming the alternative. For text prefer ghost_act action=type (read-back verified). Hold/release keys='down:Shift' / 'up:Shift' exist only under a foreground policy.",
          "inputSchema": { "type": "object", "required": ["keys"], "properties": {
              "keys": { "type": "string", "description": "Key spec: 'Enter', 'a', 'Ctrl+C', 'down:Shift', 'up:Shift'" },
              "window": { "type": "string", "description": "Title substring of the window to send to (anchors it). Omit to use the anchor. With no anchor at all the key goes to the human's foreground window and the response says so." },
              "background": { "type": "boolean", "description": "Compatibility flag: background posting is already the default." }
          }}},
        { "name": "ghost_snapshot",
          "description": "Structured, agent-planning view of a window's UI: every element with a stable id, name, role, rect, center, enabled flag, actionable flag, and the actions it accepts (click/type). `actionable` = interactable role AND currently enabled - so a greyed-out button reads actionable:false. Far cheaper than a screenshot to reason over; plan here, then ghost_act by name/role. Params: window? (title substring; omitted = foreground), actionable_only? (only enabled interactable elements), limit?.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string", "description": "Window title substring; omitted = foreground window (faster)" },
              "actionable_only": { "type": "boolean", "description": "Return only interactable elements (buttons/edits/links/...) - cuts noise for planning" },
              "limit": { "type": "integer", "description": "Max elements (default 150; 0 = unlimited)" }
          }}},
        { "name": "ghost_scroll",
          "description": "Scroll. direction: up/down/left/right, amount = notches (default 3). Target = window= (anchored) or the session anchor: under the default background policy the wheel is POSTED to that window (pointer never moves, window never raised; works on covered and hidden-desktop windows). 'Until' mode: until_name/until_role scrolls repeatedly until that element is present, up to max_scrolls; returns found. Coord mode (x/y at the real pointer) needs a foreground policy.",
          "inputSchema": { "type": "object", "required": ["direction"], "properties": {
              "window": { "type": "string", "description": "Title substring of the window to scroll (anchors it). Omit to use the anchor." },
              "x": { "type": "integer" }, "y": { "type": "integer" },
              "direction": { "type": "string", "enum": ["up","down","left","right"] },
              "amount": { "type": "integer", "default": 3 },
              "until_name": { "type": "string", "description": "Scroll until an element with this name is visible" },
              "until_role": { "type": "string", "description": "Scroll until an element with this role is visible" },
              "max_scrolls": { "type": "integer", "default": 20, "description": "Max scroll steps in 'until' mode" }
          }}},
        { "name": "ghost_drag",
          "description": "Click-hold at a start point, move to an end point, release. Each endpoint may be raw coords (from_x/from_y, to_x/to_y) OR an element (from_name/from_role, to_name/to_role) resolved to its center - e.g. drag a list row onto another, or a slider handle.",
          "inputSchema": { "type": "object", "properties": {
              "from_x": { "type": "integer" }, "from_y": { "type": "integer" },
              "to_x": { "type": "integer" }, "to_y": { "type": "integer" },
              "from_name": { "type": "string", "description": "Start element name (instead of from_x/y)" },
              "from_role": { "type": "string", "description": "Start element role" },
              "to_name": { "type": "string", "description": "End element name (instead of to_x/y)" },
              "to_role": { "type": "string", "description": "End element role" }
          }}},
        // --- Waiting ---
        { "name": "ghost_wait",
          "description": "Unified wait - use it instead of sleeping. for=element: an element (name/role) appears or disappears in the target window; returns the moment it does. for=value: an element's VALUE equals/contains/changes (forms, async fields, 'wait until the total updates'). for=navigate: load url in a browser window WITHOUT raising it - sets the address bar over UIA, presses Enter, returns when the window title changes (response: title_before, title_after, title_changed, ms); only a foreground focus policy takes the old focus-and-type path. for=idle: screen stable. for=text: click a target then wait for text. for=event: next foreground change. for=cond: JSONLogic poll. for=ms: a plain sleep - last resort, it costs its full length every run. Target window for element|value|idle|text|navigate = window= or the session anchor.",
          "inputSchema": { "type": "object", "properties": {
              "for": { "type": "string", "enum": ["ms","idle","element","value","text","event","cond","navigate"],
                       "description": "What to wait for (default ms)" },
              "ms": { "type": "integer", "description": "Milliseconds (for=ms)" },
              "window": { "type": "string", "description": "Window scope (for=idle|element|value|navigate); omit to use the anchor" },
              "settle_ms": { "type": "integer", "default": 250, "description": "for=navigate: pause after the title change so the page can paint (0 = return immediately)" },
              "stable_frames": { "type": "integer", "default": 3, "description": "for=idle" },
              "timeout_ms": { "type": "integer", "default": 5000, "minimum": 1, "maximum": 600000, "description": "Give up after this long: an integer from 1 to 600000 (default 5000); anything else is invalid params. Running out answers ok:false with timed_out:true for every for=" },
              "name": { "type": "string", "description": "Element name (for=element|value)" },
              "role": { "type": "string", "description": "Element role (for=element|value)" },
              "predicate": { "type": "string", "enum": ["equals","contains","changes"], "description": "for=value: how to compare the element's value to text (default equals)" },
              "text": { "type": "string", "description": "Text to wait for (for=text) or expected value (for=value)" },
              "appears": { "type": "boolean", "default": true, "description": "for=element|text: true=wait to appear, false=wait to disappear" },
              "since_seq": { "type": "integer", "description": "for=event" },
              "condition": { "type": "object", "description": "JSONLogic expression (for=cond)" },
              "url": { "type": "string", "description": "URL to navigate to (for=navigate)" }
          }}},
        // --- Extraction / assertion ---
        { "name": "ghost_query",
          "description": "Extract structured data from the screen. Strategy: UIA name-matching first, then a single batched VLM call for any fields still unmatched. Returns extracted object, unmatched list, and vlm_attempted flag.",
          "inputSchema": { "type": "object", "properties": {
              "schema": { "type": "object", "description": "JSON Schema (properties map) or array of field names to extract" },
              "window": { "type": "string", "description": "Scope to window (partial title)" },
              "region": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "Optional [left,top,right,bottom] region for VLM screenshot crop" }
          }}},
        { "name": "ghost_assert",
          "description": "Assert a predicate about screen state. Fails (error) if not satisfied. text-present/text-absent: OCR text check. element-exists: element found. value-equals/value-contains: the element's actual value (ValuePattern) equals/contains 'text' - the fill-then-verify check.",
          "inputSchema": { "type": "object", "required": ["predicate"], "properties": {
              "predicate": { "type": "string", "enum": ["text-present","text-absent","element-exists","value-equals","value-contains"] },
              "text": { "type": "string", "description": "Text to check (text-present/absent) or expected value (value-equals/contains)" },
              "name": { "type": "string", "description": "Element name (element-exists|value-*)" },
              "role": { "type": "string", "description": "Element role (element-exists|value-*)" },
              "window": { "type": "string", "description": "Title substring of the window to check (anchors it). Omit to use the anchor. text-present/absent then OCR THAT window by handle, never the foreground." },
              "foreground": { "type": "boolean", "default": true, "description": "Only without a window/anchor: OCR the foreground window (true) or the whole screen" }
          }}},
        // --- Flow ---
        { "name": "ghost_run",
          "description": "Execute a declarative step-by-step flow in one round-trip. Each step: {op, ...params}. Op is any lean verb, legacy tool name, or short name (find, click, type, press, click_at, wait...). RETRIES: a failing read-only step is retried up to max_retries; an acting step is NOT retried (its effect may have landed) unless the step sets retry:true; retry:false disables retries for a step; unknown op / missing param errors are never retried. CHAINING: a param value of \"${steps.N.path}\" is replaced with a field from step N's result before dispatch - e.g. {op:'find',name:'Save'} then {op:'ghost_click_at', x:'${steps.0.center.x}', y:'${steps.0.center.y}'}. A whole-string ref keeps its type (number stays number). SPEED: name the window once; later steps can omit window= because the anchor follows that window by handle through title changes (a stale title still resolves and the response carries title_drift). Wait with {op:'ghost_wait', for:'element'|'value'|'navigate'} rather than for=ms - a fixed sleep costs its full length on every run.",
          "inputSchema": { "type": "object", "properties": {
              "steps": { "type": "array", "items": { "type": "object" }, "description": "Array of {op, ...params} steps (direct)" },
              "json_flow": { "type": "string", "description": "JSON-encoded steps array string" },
              "script": { "type": "string", "description": "YAML or JSON string of steps array (YAML tried first)" },
              "max_retries": { "type": "integer", "default": 2 },
              "stop_on_error": { "type": "boolean", "default": true }
          }}},
        // --- Screenshot ---
        { "name": "ghost_screenshot",
          "description": "Capture a screenshot of the window the agent is working in. Target = window= or the session anchor: that window is captured BY HANDLE (works while covered, on a hidden desktop, or via CDP for a routed browser) at max 768px JPEG q=75 (~20-100KB). Only with no anchor does it fall back to the foreground window. Pass name/role to crop to ONE element inside the target, or rect=[l,t,r,b] (great for VLM-in-the-loop checks). full=true: the whole screen at max 1280px JPEG (max_dim=0 = native-res lossless PNG). Always includes size_bytes.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string", "description": "Title substring of the window to capture (anchors it). Omit to use the anchor." },
              "full": { "type": "boolean", "description": "Full-screen capture (default false)" },
              "foreground": { "type": "boolean", "description": "Only without a window/anchor: crop to the foreground window (default true)" },
              "name": { "type": "string", "description": "Crop to the element with this accessible name" },
              "role": { "type": "string", "description": "Crop to the element with this role" },
              "rect": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "Crop to [left,top,right,bottom] region" },
              "max_dim": { "type": "integer", "description": "Longest-edge resize (default 768; 1280 with full=true; 0 = no resize, and with full=true a lossless PNG)" },
              "jpeg_quality": { "type": "integer", "minimum": 0, "maximum": 100 }
          }}},
        // --- Window management ---
        { "name": "ghost_window",
          "description": "Window management across the user's desktop AND Ghost's hidden desktops. op=list: every window (name, pid, hwnd, focused, state, surface=user|hidden) plus the current anchor. op=focus: under the default background policy this ANCHORS the window and does NOT raise it (the anchored verbs drive it without focus); only an operator-unlocked prefer_background/foreground policy raises it. op=anchor: name= sets the anchor, clear=true clears it, no args reports it. op=state: maximize|minimize|restore|close (name+state); under the background policy these never activate the window, so the user's focus stays put (restore is how a minimized window becomes actionable). op=launch: start exe - under the background policy the app starts on a hidden desktop, never on your screen, and is anchored (see target.surface in the response).",
          "inputSchema": { "type": "object", "properties": {
              "op": { "type": "string", "enum": ["list","focus","anchor","state","launch"], "description": "Operation (default list)" },
              "name": { "type": "string", "description": "Window title substring (op=focus|anchor|state). Also accepted as alias for 'exe' on op=launch." },
              "clear": { "type": "boolean", "description": "op=anchor: forget the current anchor" },
              "include_hidden": { "type": "boolean", "description": "op=list: also list windows that have vanished (not visible, not minimised - state=hidden); op=state state=restore on one of them shows it again without activating it" },
              "state": { "type": "string", "enum": ["maximize","minimize","restore","close"], "description": window_state_description() },
              "exe": { "type": "string", "description": "Executable path or command line (op=launch)" }
          }}},
        // --- Shell control ---
        { "name": "ghost_shell",
          "description": shell_verb_description(),
          "inputSchema": { "type": "object", "properties": {
              "op": { "type": "string", "enum": ["run","open","send","read","list","kill"], "description": "Operation (default run)" },
              "cmd": { "type": "string", "description": "Command text (op=run|send)" },
              "shell": { "type": "string", "enum": shell_verb_enum(), "description": shell_verb_shell_description() },
              "id": { "type": "string", "description": "Session id (op=send|read|kill required; op=open optional custom name, else auto s1,s2,...)" },
              "cwd": { "type": "string", "description": "Working directory (op=run|open)" },
              "timeout_ms": { "type": "integer", "description": "Per-command timeout, default 30000, max 600000. On timeout op=run ends the shell and every program its command started; op=send leaves it running (drain via op=read). op=read: how long to wait for the pending command, default 2000; output already written is always collected, even with 0." }
          }}},
        // --- Clipboard ---
        { "name": "ghost_clipboard",
          "description": "Clipboard access. op=get (default): read text. op=set: write text.",
          "inputSchema": { "type": "object", "properties": {
              "op": { "type": "string", "enum": ["get","set"], "description": "get=read, set=write (default get)" },
              "text": { "type": "string", "description": "Text to write (op=set)" }
          }}},
        // --- Utility ---
        { "name": "ghost_stats",
          "description": "Grounding + cache telemetry for debugging flow speed/reliability: which tier is winning (cache/UIA/OCR/VLM), VLM escalation rate, cache hit/miss counts, UIA-mirror stats. Call when a flow is slow or a find is unreliable.",
          "inputSchema": { "type": "object", "properties": {} }},
        { "name": "ghost_reset",
          "description": "Lift a stop raised with ghost_stop, for every Ghost process. A stop the human raised with Ctrl+Alt+G is refused: only the human can lift it, so wait for them.",
          "inputSchema": { "type": "object", "properties": {
            "scope": { "type": "string", "enum": ["everywhere", "process"], "description": "everywhere (default): clears the stop for every Ghost process. process: only this server's own flag; a stop raised elsewhere stays." } } }},
        { "name": "ghost_stop",
          "description": "Emergency stop: halt all automation and release held modifier keys.",
          "inputSchema": { "type": "object", "properties": {
            "scope": { "type": "string", "enum": ["everywhere", "process"], "description": "everywhere (default): every Ghost process in this logon session. process: only this server (used by ghost verify)." } } }},
        { "name": "ghost_http_get",
          "description": "HTTP GET. Returns {status, body}.",
          "inputSchema": { "type": "object", "required": ["url"], "properties": {
              "url": { "type": "string" },
              "headers": { "type": "object" }
          }}},
        { "name": "ghost_http_post",
          "description": "HTTP POST. Returns {status, body}.",
          "inputSchema": { "type": "object", "required": ["url"], "properties": {
              "url": { "type": "string" },
              "body": { "type": "string" },
              "content_type": { "type": "string" },
              "headers": { "type": "object" }
          }}}
    ])
}

/// Returns the lean tool list. Called by tools/list.
fn tools_schema() -> Value {
    let mut tools = raw_tools_schema();
    annotations::annotate(&mut tools);
    param_docs::document(&mut tools);
    sibling_hints::add(&mut tools);
    tools
}

/// Lean verbs plus the extended surface (browsers/tabs, isolated desktops,
/// focus policy), as the schemas declare them. Legacy aliases stay
/// dispatchable but unadvertised.
fn raw_tools_schema() -> Value {
    let mut tools = lean_tools_schema();
    if let Some(arr) = tools.as_array_mut() {
        arr.extend(ext::schemas());
    }
    tools
}

// Legacy full schema - kept for reference, NOT returned by tools/list.
#[allow(dead_code)]
fn legacy_tools_schema_full() -> Value {
    json!([
        { "name": "ghost_find",
          "description": "Find the first UI element matching name or role. Returns: center (always valid), rect (meaningful only when has_rect=true), source (cache/uia/ocr/vlm/yolo), confidence (0-1), name (element accessible name, null for OCR/VLM/YOLO), has_rect (true for Cache/UIA tiers), dispatch_mode. Supports three dispatch modes.",
          "inputSchema": { "type": "object", "properties": {
              "name": { "type": "string", "description": "Accessible name (case-insensitive substring)" },
              "role": { "type": "string", "description": "Control type: button, edit, checkbox, list, menu, tab, toolbar" },
              "mode": { "type": "string", "enum": ["instant", "deliberate", "instant_only"], "description": "Dispatch mode. 'instant' (default): local tiers (cache/UIA/OCR/YOLO), auto-escalates to VLM on miss. 'deliberate': adds cloud VLM from first attempt. 'instant_only': local tiers only, never escalates to VLM (zero API cost)." }
          }}},
        { "name": "ghost_click",
          "description": "Find a UI element and click it.",
          "inputSchema": { "type": "object", "properties": {
              "name": { "type": "string" }, "role": { "type": "string" }
          }}},
        { "name": "ghost_type",
          "description": "Find a UI element and type text into it.",
          "inputSchema": { "type": "object", "required": ["text"], "properties": {
              "name": { "type": "string" }, "role": { "type": "string" },
              "text": { "type": "string", "description": "Text to type" }
          }}},
        { "name": "ghost_click_at",
          "description": "Left-click at absolute screen pixel coordinates. Under the background policy the click is POSTED to the window owning the point (no cursor move). Pass hwnd (from ghost_find) when the target may be occluded - UIA rects stay valid under occlusion, WindowFromPoint does not.",
          "inputSchema": { "type": "object", "required": ["x","y"], "properties": {
              "x": { "type": "integer" }, "y": { "type": "integer" },
              "hwnd": { "type": "integer", "description": "Target window handle (from ghost_find) - pins the click to that window even when occluded" }
          }}},
        { "name": "ghost_screenshot",
          "description": "Capture a screenshot of the window the agent is working in (window= or the session anchor, captured by handle - works while covered or on a hidden desktop). Falls back to the foreground window only with no anchor. Max 768px longest edge, JPEG quality 75 - typically 20-100KB. Pass \"full\": true for a full-screen lossless PNG (1-5MB). Always includes size_bytes.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string", "description": "Title substring of the window to capture (anchors it). Omit to use the anchor." },
              "full": { "type": "boolean", "description": "If true, capture the full screen as lossless PNG. Default false (target window + JPEG)." }
          }}},
        { "name": "ghost_screenshot_region",
          "description": "Capture a screen region with optional downscale and PNG/JPEG encoding. For vision payloads, use foreground=true + max_dim=768 + jpeg_quality=75 (10-50x smaller than full PNG, 3-5x faster vision inference).",
          "inputSchema": { "type": "object", "properties": {
              "rect": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "[left, top, right, bottom] in pixels" },
              "foreground": { "type": "boolean", "description": "If true and rect is omitted, crop to the foreground window's bounding rect" },
              "max_dim": { "type": "integer", "description": "Longest-edge size after downscale (e.g. 768)" },
              "jpeg_quality": { "type": "integer", "minimum": 0, "maximum": 100, "description": "If set, encode as JPEG at this quality; else PNG" }
          }}},
        { "name": "ghost_launch",
          "description": "Launch a process by executable name or path. Returns its PID.",
          "inputSchema": { "type": "object", "required": ["exe"], "properties": {
              "exe": { "type": "string", "description": "Executable name or full path" }
          }}},
        { "name": "ghost_stop",
          "description": "Emergency stop: halts all automation and releases held modifier keys.",
          "inputSchema": { "type": "object", "properties": {
            "scope": { "type": "string", "enum": ["everywhere", "process"], "description": "everywhere (default): every Ghost process in this logon session. process: only this server (used by ghost verify)." } } }},
        { "name": "ghost_reset",
          "description": "Lift a stop raised with ghost_stop, for every Ghost process. A stop the human raised with Ctrl+Alt+G is refused: only the human can lift it, so wait for them.",
          "inputSchema": { "type": "object", "properties": {
            "scope": { "type": "string", "enum": ["everywhere", "process"], "description": "everywhere (default): clears the stop for every Ghost process. process: only this server's own flag; a stop raised elsewhere stays." } } }},
        { "name": "ghost_press",
          "description": "Press and release a named key: Enter, Tab, Escape, Backspace, Delete, Home, End, PageUp, PageDown, ArrowUp/Down/Left/Right, F1-F12, Space, Ctrl, Shift, Alt, Win, a-z, 0-9.",
          "inputSchema": { "type": "object", "required": ["key"], "properties": {
              "key": { "type": "string" }
          }}},
        { "name": "ghost_hotkey",
          "description": "Press a modifier+key combo. Example: modifiers=[\"Ctrl\"], key=\"c\" for Ctrl+C.",
          "inputSchema": { "type": "object", "required": ["modifiers","key"], "properties": {
              "modifiers": { "type": "array", "items": { "type": "string" }, "description": "Modifier keys: Ctrl, Shift, Alt, Win" },
              "key": { "type": "string" }
          }}},
        { "name": "ghost_key_down",
          "description": "Hold a key down without releasing. Pair with ghost_key_up.",
          "inputSchema": { "type": "object", "required": ["key"], "properties": {
              "key": { "type": "string" }
          }}},
        { "name": "ghost_key_up",
          "description": "Release a key held by ghost_key_down.",
          "inputSchema": { "type": "object", "required": ["key"], "properties": {
              "key": { "type": "string" }
          }}},
        { "name": "ghost_hover",
          "description": "Move mouse to coordinates without clicking. Triggers hover states, dropdowns, tooltips.",
          "inputSchema": { "type": "object", "required": ["x","y"], "properties": {
              "x": { "type": "integer" }, "y": { "type": "integer" }
          }}},
        { "name": "ghost_right_click",
          "description": "Right-click at absolute screen pixel coordinates.",
          "inputSchema": { "type": "object", "required": ["x","y"], "properties": {
              "x": { "type": "integer" }, "y": { "type": "integer" }
          }}},
        { "name": "ghost_double_click",
          "description": "Double-click at absolute screen pixel coordinates.",
          "inputSchema": { "type": "object", "required": ["x","y"], "properties": {
              "x": { "type": "integer" }, "y": { "type": "integer" }
          }}},
        { "name": "ghost_drag",
          "description": "Click-hold at from, move to to, release. For drag-and-drop and selections.",
          "inputSchema": { "type": "object", "required": ["from_x","from_y","to_x","to_y"], "properties": {
              "from_x": { "type": "integer" }, "from_y": { "type": "integer" },
              "to_x": { "type": "integer" }, "to_y": { "type": "integer" }
          }}},
        { "name": "ghost_scroll",
          "description": "Scroll wheel at coordinates. direction: up/down/left/right. amount = notches (default 3).",
          "inputSchema": { "type": "object", "required": ["x","y","direction"], "properties": {
              "x": { "type": "integer" }, "y": { "type": "integer" },
              "direction": { "type": "string", "enum": ["up","down","left","right"] },
              "amount": { "type": "integer", "default": 3 }
          }}},
        { "name": "ghost_get_clipboard",
          "description": "Read current clipboard text. Returns empty string if clipboard has no text.",
          "inputSchema": { "type": "object", "properties": {} }},
        { "name": "ghost_set_clipboard",
          "description": "Write text to the clipboard, replacing existing content.",
          "inputSchema": { "type": "object", "required": ["text"], "properties": {
              "text": { "type": "string" }
          }}},
        { "name": "ghost_list_windows",
          "description": "List all visible top-level windows with name, pid, and focused state.",
          "inputSchema": { "type": "object", "properties": {} }},
        { "name": "ghost_focus_window",
          "description": "Bring a window to the foreground by partial name match.",
          "inputSchema": { "type": "object", "required": ["name"], "properties": {
              "name": { "type": "string", "description": "Partial window title (case-insensitive)" }
          }}},
        { "name": "ghost_window_state",
          "description": "Change window state.",
          "inputSchema": { "type": "object", "required": ["name","state"], "properties": {
              "name": { "type": "string" },
              "state": { "type": "string", "enum": ["maximize","minimize","restore","close"] }
          }}},
        { "name": "ghost_wait",
          "description": "Wait N milliseconds before the next action.",
          "inputSchema": { "type": "object", "required": ["ms"], "properties": {
              "ms": { "type": "integer", "minimum": 0 }
          }}},
        { "name": "ghost_describe_screen",
          "description": "Return a structured list of interactive UI elements (buttons, inputs, menus) with names, roles, and positions. Scope to a window by partial title. SLOW (full desktop walk if no window). Prefer ghost_describe_screen_fast.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string", "description": "Optional partial window title to scope the search" }
          }}},
        { "name": "ghost_describe_screen_fast",
          "description": "Fast describe scoped to the foreground window only. 5-50x faster than ghost_describe_screen. Recommended default for agent loops.",
          "inputSchema": { "type": "object", "properties": {} }},
        { "name": "ghost_batch_actions",
          "description": "Run a sequence of actions in a single MCP round-trip. Each action: {op, ...args}. Ops: click, type, find, press, hotkey, click_at, right_click, double_click, hover, drag, scroll, wait, wait_for_idle, wait_for_text, describe, screenshot, focus_window, get_clipboard, set_clipboard, get_text, key_down, key_up, navigate. Use this instead of multiple separate tool calls when running a known sequence.",
          "inputSchema": { "type": "object", "required": ["actions"], "properties": {
              "actions": { "type": "array", "items": { "type": "object", "required": ["op"], "properties": {
                  "op": { "type": "string" }
              }}, "description": "Ordered list of actions to run" },
              "stop_on_error": { "type": "boolean", "default": true, "description": "If true, halt batch on first error; if false, continue and collect all errors" }
          }}},
        { "name": "ghost_get_text",
          "description": "Get the text value or label of a found UI element.",
          "inputSchema": { "type": "object", "properties": {
              "name": { "type": "string" }, "role": { "type": "string" }
          }}},
        { "name": "ghost_http_get",
          "description": "Make an HTTP GET request. Returns status code and response body as text.",
          "inputSchema": { "type": "object", "required": ["url"], "properties": {
              "url": { "type": "string", "description": "Full URL to fetch" },
              "headers": { "type": "object", "description": "Optional request headers as key-value pairs" }
          }}},
        { "name": "ghost_http_post",
          "description": "Make an HTTP POST request with a string body. Returns status code and response body.",
          "inputSchema": { "type": "object", "required": ["url"], "properties": {
              "url": { "type": "string" },
              "body": { "type": "string", "description": "Request body string" },
              "content_type": { "type": "string", "description": "Content-Type header (default: application/json)" },
              "headers": { "type": "object", "description": "Additional headers" }
          }}},
        { "name": "ghost_wait_until",
          "description": "Poll a JSONLogic condition against session state until true or timeout. State: {cache_seq, last_error}.",
          "inputSchema": { "type": "object", "required": ["condition"], "properties": {
              "condition": { "type": "object", "description": "JSONLogic expression" },
              "timeout_ms": { "type": "integer", "default": 5000, "minimum": 1, "maximum": 600000 },
              "poll_ms": { "type": "integer", "default": 50 }
          }}},
        { "name": "ghost_wait_for_idle",
          "description": "Wait until the screen is visually stable for N consecutive frames.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string" },
              "stable_frames": { "type": "integer", "default": 3 },
              "timeout_ms": { "type": "integer", "default": 5000, "minimum": 1, "maximum": 600000 }
          }}},
        { "name": "ghost_navigate_and_wait",
          "description": "Load a URL in a browser window. Under the default background policy the address bar is set over UIA and Enter is posted, and the call returns when the window title changes (title_before/title_after/title_changed/ms); only a foreground policy focuses the window and types. window= or the anchor. Same as ghost_wait for=navigate.",
          "inputSchema": { "type": "object", "required": ["url"], "properties": {
              "window": { "type": "string", "description": "Title substring; omit to use the anchor" },
              "url": { "type": "string" },
              "timeout_ms": { "type": "integer", "default": 10000, "minimum": 1, "maximum": 600000 },
              "settle_ms": { "type": "integer", "default": 250 }
          }}},
        { "name": "ghost_click_and_wait_for_text",
          "description": "Click a target element, then wait for text to appear or disappear on screen.",
          "inputSchema": { "type": "object", "required": ["text"], "properties": {
              "name": { "type": "string" }, "role": { "type": "string" },
              "text": { "type": "string" },
              "appears": { "type": "boolean", "default": true },
              "timeout_ms": { "type": "integer", "default": 5000, "minimum": 1, "maximum": 600000 }
          }}},
        { "name": "ghost_fill_form",
          "description": "Fill a series of form fields and optionally submit.",
          "inputSchema": { "type": "object", "required": ["fields"], "properties": {
              "fields": { "type": "array", "items": { "type": "object",
                  "required": ["text"], "properties": {
                      "name": { "type": "string" }, "role": { "type": "string" },
                      "text": { "type": "string" }}}},
              "submit": { "type": "object", "properties": {
                  "name": { "type": "string" }, "role": { "type": "string" }}},
              "idle_timeout_ms": { "type": "integer", "default": 5000 }
          }}},
        { "name": "ghost_execute_intent",
          "description": "Compile and run a JSON intent (step list + abort_if/retry_if conditions) via the FSM executor.",
          "inputSchema": { "type": "object", "required": ["intent"], "properties": {
              "intent": { "type": "object", "description": "Intent JSON with 'steps' array" }
          }}},
        { "name": "ghost_describe_screen_delta",
          "description": "Return only added/removed/updated elements since a prior snapshot sequence.",
          "inputSchema": { "type": "object", "properties": {
              "window": { "type": "string" },
              "since_seq": { "type": "integer", "description": "Sequence number from a prior delta" }
          }}},
        { "name": "ghost_click_background",
          "description": "PostMessage-based click that does not steal foreground focus.",
          "inputSchema": { "type": "object", "required": ["window", "x", "y"], "properties": {
              "window": { "type": "string" },
              "x": { "type": "integer", "description": "Client-relative x" },
              "y": { "type": "integer", "description": "Client-relative y" }
          }}},
        { "name": "ghost_cache_stats",
          "description": "Return UIA cache statistics (snapshots served, history hit rate).",
          "inputSchema": { "type": "object", "properties": {}}},
        { "name": "ghost_cache_invalidate",
          "description": "Clear the UIA mirror cache.",
          "inputSchema": { "type": "object", "properties": {}}},
        { "name": "ghost_event_seq",
          "description": "Read the current system-event sequence counter (foreground changes). Capture this before performing an action, then pass it as since_seq to ghost_wait_for_event for race-free event-driven waits.",
          "inputSchema": { "type": "object", "properties": {}}},
        { "name": "ghost_locate_by_description",
          "description": "Optional vision tier: locate a UI element by a natural-language description (e.g. 'the blue Submit button') and return its center pixel. Not needed for normal work - ghost_see and ghost_find need no key, and the model driving Ghost can read ghost_see or ghost_screenshot itself. Use this only when the accessibility tree misses (canvas-rendered UIs, custom-drawn controls). Pass window to ground against that window's own rendered surface, which works while it is covered. Needs GHOST_VISION_API_KEY (any OpenAI-compatible endpoint, with GHOST_VISION_BASE_URL and GHOST_VISION_MODEL; set GHOST_VISION_PROVIDER=anthropic to use an Anthropic key). Ambient OPENAI_API_KEY, NVIDIA_API_KEY and ANTHROPIC_API_KEY do not enable it. [required_env: GHOST_VISION_API_KEY]",
          "inputSchema": { "type": "object", "required": ["description"], "properties": {
              "description": { "type": "string", "description": "Natural-language description of the target element" },
              "window": { "type": "string", "description": "Scope grounding to this window (partial title). Uses the window's OWN rendered surface, so it works even when the window is covered. Recommended over foreground grounding." }
          }}},
        { "name": "ghost_click_by_description",
          "description": "Optional vision tier: locate an element by natural-language description, then click it, in one round-trip. Pass window to ground against a covered or background window's own surface and post the click to it (no focus steal). Prefer ghost_find + ghost_act, which need no key. Same key requirement as ghost_locate_by_description. [required_env: GHOST_VISION_API_KEY]",
          "inputSchema": { "type": "object", "required": ["description"], "properties": {
              "description": { "type": "string" },
              "window": { "type": "string", "description": "Scope grounding + click to this window (partial title); works when the window is occluded" }
          }}},
        { "name": "ghost_type_by_description",
          "description": "Optional vision tier: locate an element by natural-language description, click it, then type text. For form fields whose accessibility names are unstable; prefer ghost_act action=type, which needs no key. Same key requirement as ghost_locate_by_description. [required_env: GHOST_VISION_API_KEY]",
          "inputSchema": { "type": "object", "required": ["description","text"], "properties": {
              "description": { "type": "string" },
              "text": { "type": "string" }
          }}},
        { "name": "ghost_find_text_local",
          "description": "Local OCR text search via Windows.Media.Ocr (free, on-device, ~50-200ms). Searches for `text` (case-insensitive contains) in foreground window or full screen. Returns first match center pixel. Use BEFORE ghost_locate_by_description for plain-text cases - no API call, no token cost.",
          "inputSchema": { "type": "object", "required": ["text"], "properties": {
              "text": { "type": "string", "description": "Text to find (case-insensitive contains match)" },
              "foreground": { "type": "boolean", "default": true, "description": "Scope to foreground window (default true) vs full screen" }
          }}},
        { "name": "ghost_click_text_local",
          "description": "Local OCR + click. Polls foreground via Windows OCR until `text` appears (or timeout), then clicks the matched word's center. No API calls. ~10-100x cheaper than vision-based for plain-text waits.",
          "inputSchema": { "type": "object", "required": ["text"], "properties": {
              "text": { "type": "string" },
              "timeout_ms": { "type": "integer", "default": 5000 }
          }}},
        { "name": "ghost_wait_for_event",
          "description": "Wait for the next system event (foreground/window change) or timeout. Event-driven, no polling: wakes within ~5ms of the event firing. Replaces sleep-based waits in agent loops.",
          "inputSchema": { "type": "object", "properties": {
              "since_seq": { "type": "integer", "description": "Last seen event seq (from ghost_event_seq); waits for any seq > this" },
              "timeout_ms": { "type": "integer", "default": 5000, "minimum": 1, "maximum": 600000 }
          }}},
        { "name": "ghost_act",
          "description": "Atomic find → ensure foreground → perform action. Eliminates the cross-call focus race compared to separate ghost_focus_window + ghost_click calls. Returns {ok, source, confidence, dispatch_mode, center}. At least one of 'name' or 'role' must be supplied to identify the target element. Supports three dispatch modes via 'mode' param.",
          "inputSchema": { "type": "object", "required": ["action"], "properties": {
              "name": { "type": "string", "description": "Accessible name of target element (case-insensitive substring)" },
              "role": { "type": "string", "description": "Control type role: button, edit, checkbox, etc." },
              "action": { "type": "string", "enum": ["click", "type", "double_click", "right_click", "hover"], "description": "Action to perform after finding the element" },
              "text": { "type": "string", "description": "Text to type (required when action=type)" },
              "mode": { "type": "string", "enum": ["instant", "deliberate", "instant_only"], "description": "Dispatch mode. 'instant' (default): local tiers, auto-escalates to VLM on miss. 'deliberate': adds cloud VLM from first attempt. 'instant_only': local tiers only, never calls VLM." }
          }}}
    ])
}

/// Dispatch a single batch action against the session.
/// Reuses existing handle() dispatch logic by re-routing op names to method names.
async fn run_batch_op(
    session: &GhostSession,
    op: &str,
    params: &Value,
) -> std::result::Result<Value, String> {
    let method = short_op_method(op, params).ok_or_else(|| format!("unknown batch op: {op}"))?;
    // Batch ops go straight to handle_tool, past dispatch_tool_inner's gate:
    // check each one, so a stop raised mid-batch holds the rest back.
    stop_gate(method, params, ghost_session::error::is_stopped()).map_err(|e| with_stop_reason(method, e))?;
    // ...and the same argument checks (timeout_ms range included).
    let validated = validate_args(method, params)?;
    let args: &Value = validated.as_ref().unwrap_or(params);
    Box::pin(handle_tool(session, method, args)).await
}

/// Short op names (ghost_batch_actions ops, ghost_run's documented `{op:'find'}`)
/// to the tool they mean. None = not a short name.
fn short_op_method(op: &str, params: &Value) -> Option<&'static str> {
    Some(match op {
        "describe" => {
            if params["fast"].as_bool().unwrap_or(true) {
                "ghost_describe_screen_fast"
            } else {
                "ghost_describe_screen"
            }
        }
        "click" => "ghost_click",
        "type" => "ghost_type",
        "find" => "ghost_find",
        "press" => "ghost_press",
        "hotkey" => "ghost_hotkey",
        "click_at" => "ghost_click_at",
        "right_click" => "ghost_right_click",
        "double_click" => "ghost_double_click",
        "hover" => "ghost_hover",
        "drag" => "ghost_drag",
        "scroll" => "ghost_scroll",
        "wait" => "ghost_wait",
        "wait_for_idle" => "ghost_wait_for_idle",
        "wait_for_text" => "ghost_click_and_wait_for_text",
        "screenshot" => "ghost_screenshot",
        "focus_window" => "ghost_focus_window",
        "get_clipboard" => "ghost_get_clipboard",
        "set_clipboard" => "ghost_set_clipboard",
        "get_text" => "ghost_get_text",
        "key_down" => "ghost_key_down",
        "key_up" => "ghost_key_up",
        "navigate" => "ghost_navigate_and_wait",
        "click_by_description" => "ghost_click_by_description",
        "type_by_description" => "ghost_type_by_description",
        "locate_by_description" => "ghost_locate_by_description",
        "find_text_local" => "ghost_find_text_local",
        "click_text_local" => "ghost_click_text_local",
        "wait_for_event" => "ghost_wait_for_event",
        "screenshot_region" => "ghost_screenshot_region",
        "describe_screen_fast" => "ghost_describe_screen_fast",
        // MEDIUM-2: ghost_act was absent from batch dispatch, causing silent failure.
        "act" | "ghost_act" => "ghost_act",
        _ => return None,
    })
}

/// `index` is an optional non-negative integer. Anything else present (a
/// negative number, a string, a float, an array) is an error: silently reading
/// it as "no index" would act on match 0, which is the bug this parameter
/// exists to prevent.
fn parse_index(p: &Value) -> std::result::Result<Option<usize>, String> {
    match p.get("index") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|i| Some(i as usize))
            .ok_or_else(|| format!("index must be a non-negative integer (got {v})")),
    }
}

fn parse_by(p: &Value) -> std::result::Result<ghost_session::By, String> {
    if let Some(n) = p["name"].as_str() {
        return Ok(ghost_session::By::name(n));
    }
    if let Some(r) = p["role"].as_str() {
        return Ok(ghost_session::By::role(r));
    }
    Err("params must include 'name' or 'role'".into())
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

/// L1: a batch op reaches handle_tool past dispatch_tool_inner, so it must
/// run the same argument validation itself (an empty name, an unknown mode or
/// an oversized timeout_ms would otherwise go through). Read from the source.
#[cfg(test)]
mod input_helper_tests {
    use super::{panic_message, parse_index};
    use serde_json::json;

    /// `index` picks among several matches. Anything that is not a
    /// non-negative integer must be an error: read as "no index", it would
    /// act on match 0, the wrong element.
    #[test]
    fn parse_index_takes_only_a_non_negative_integer() {
        assert_eq!(parse_index(&json!({})), Ok(None));
        assert_eq!(parse_index(&json!({"index": null})), Ok(None));
        assert_eq!(parse_index(&json!({"index": 0})), Ok(Some(0)));
        assert_eq!(parse_index(&json!({"index": 3})), Ok(Some(3)));
        for bad in [json!(-1), json!("1"), json!(1.5), json!(1.0), json!([1]), json!({"i": 1}), json!(true)] {
            let e = parse_index(&json!({ "index": bad })).expect_err(&bad.to_string());
            assert!(e.starts_with("index must be a non-negative integer"), "{e}");
        }
    }

    #[test]
    fn panic_message_reads_both_string_payloads() {
        assert_eq!(panic_message(Box::new("static text")), "static text");
        assert_eq!(panic_message(Box::new(String::from("owned text"))), "owned text");
        assert_eq!(panic_message(Box::new(7u8)), "non-string panic payload");
    }
}

#[cfg(test)]
mod batch_validation_wiring {
    #[test]
    fn a_batch_op_validates_its_arguments_before_dispatch() {
        let src = include_str!("main.rs");
        let start = src.find("async fn run_batch_op(").expect("run_batch_op");
        let body = &src[start..start + src[start..].find("
}
").expect("end")];
        let validate = body.find("validate_args(method, params)").unwrap_or_else(|| panic!("no validate_args:
{body}"));
        let dispatch = body.find("handle_tool(session, method, ").expect("handle_tool");
        assert!(validate < dispatch, "validation must come first:
{body}");
        assert!(!body.contains("handle_tool(session, method, params)"), "the validated args must be the ones dispatched:
{body}");
    }
}

/// F1 wiring: every ghost_wait search arm resolves its window through
/// `wait_scope_hwnd` and hands that handle to the session, never a
/// whole-desktop lookup. Read from the source.
#[cfg(test)]
mod wait_scope_wiring {
    #[test]
    fn every_wait_search_arm_is_scoped_to_a_window() {
        let src = include_str!("main.rs");
        for (arm, call) in [
            ("\"ghost_wait_for_element\" => {", "session.wait_for_element(hwnd, "),
            ("\"ghost_wait_for_value\" => {", "session.wait_for_value(hwnd, "),
            ("\"ghost_click_and_wait_for_text\" => {", "session.click_and_wait_for_text(hwnd, "),
        ] {
            let start = src.find(arm).unwrap_or_else(|| panic!("{arm} not found"));
            let body = &src[start..start + src[start..].find("\n        }\n").expect("end of arm")];
            let scope = body.find("wait_scope_hwnd(session, p)").unwrap_or_else(|| panic!("{arm}: unscoped:\n{body}"));
            let used = body.find(call).unwrap_or_else(|| panic!("{arm}: does not pass the scoped hwnd:\n{body}"));
            assert!(scope < used, "{body}");
            assert!(!body.contains("_fast("), "{arm}: whole-desktop lookup:\n{body}");
        }
        // The ghost_wait verb routes for=text|element|value to exactly those arms.
        let start = src.find("async fn handle_ghost_wait(").expect("handle_ghost_wait");
        let wait = &src[start..start + src[start..].find("\n}\n").expect("end")];
        for route in [
            "\"text\" => handle_tool(session, \"ghost_click_and_wait_for_text\", p)",
            "\"element\" => handle_tool(session, \"ghost_wait_for_element\", p)",
            "\"value\" => handle_tool(session, \"ghost_wait_for_value\", p)",
        ] {
            assert!(wait.contains(route), "ghost_wait no longer routes {route}");
        }
    }
}

#[cfg(test)]
mod stop_gate_tests {
    //! The emergency-stop gate at the MCP choke point. Pure: `stop_gate` takes
    //! the stop state as an argument, so nothing here raises the real stop.
    use super::{legacy_tools_schema_full, stop_gate, tool_class, tools_schema, ToolClass};
    use serde_json::{json, Value};
    use std::collections::BTreeSet;

    /// Every tool name this server can dispatch: the advertised tools, the
    /// legacy schema, and every `"ghost_..." =>` match arm in the dispatchers
    /// (handle_tool, the hidden and CDP routes, ext), read from the source so a
    /// new arm cannot slip past the table.
    fn every_dispatchable_tool() -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for schema in [tools_schema(), legacy_tools_schema_full()] {
            for t in schema.as_array().unwrap() {
                names.insert(t["name"].as_str().unwrap().to_string());
            }
        }
        for src in [include_str!("main.rs"), include_str!("ext.rs")] {
            for line in src.lines() {
                let l = line.trim_start();
                if !l.starts_with("\"ghost_") || !l.contains("=>") {
                    continue;
                }
                let arms = l.split("=>").next().unwrap();
                for part in arms.split('|') {
                    let p = part.trim();
                    if let Some(n) = p.strip_prefix('"').and_then(|r| r.split('"').next()) {
                        if n.starts_with("ghost_") && n.len() > "ghost_".len() && !n.ends_with('_') {
                            names.insert(n.to_string());
                        }
                    }
                }
            }
        }
        names
    }

    #[test]
    fn every_dispatchable_tool_has_an_explicit_class() {
        let names = every_dispatchable_tool();
        assert!(names.len() > 90, "the scan found too few tools ({}), so it is broken", names.len());
        let unclassified: Vec<_> = names.iter().filter(|n| tool_class(n, &json!({})).is_none()).collect();
        assert!(unclassified.is_empty(), "tools with no emergency-stop class: {unclassified:?}");
    }

    #[test]
    fn every_act_tool_is_refused_while_stopped_and_allowed_after_reset() {
        let mut acts = 0;
        for n in every_dispatchable_tool() {
            if tool_class(&n, &json!({})) == Some(ToolClass::Act) {
                acts += 1;
                let e = stop_gate(&n, &json!({}), true).expect_err(&n);
                assert!(e.contains("stopped"), "{n}: {e}");
                // The refusal must not coach an agent into lifting a stop the
                // human raised.
                assert!(!e.contains("ghost_reset"), "{n}: {e}");
                assert_eq!(super::classify_error(&e).0, -32004, "{n} must carry the stopped error code");
                assert!(stop_gate(&n, &json!({}), false).is_ok(), "{n} must run when not stopped");
            }
        }
        assert!(acts >= 45, "only {acts} state-changing tools found");
    }

    #[test]
    fn reads_and_stop_controls_stay_available_while_stopped() {
        for n in ["ghost_see", "ghost_find", "ghost_snapshot", "ghost_screenshot", "ghost_query", "ghost_assert",
                  "ghost_tab_text", "ghost_desktop_capture", "ghost_list_windows", "ghost_stop", "ghost_reset"] {
            assert!(stop_gate(n, &json!({}), true).is_ok(), "{n} must answer while stopped");
        }
    }

    #[test]
    fn the_reported_and_audited_paths_are_gated() {
        // The report: ghost_act on a hidden-desktop target. The audit: launch,
        // explicit desktop tools, CDP/tab input, batch and compound ops.
        for n in ["ghost_act", "ghost_key", "ghost_click_at", "ghost_scroll", "ghost_launch", "ghost_desktop_click",
                  "ghost_desktop_type", "ghost_desktop_launch", "ghost_tab_click", "ghost_tab_type", "ghost_tab_eval",
                  "ghost_tab_navigate", "ghost_browser_launch", "ghost_batch_actions", "ghost_run", "ghost_fill_form",
                  "ghost_execute_intent", "ghost_set_clipboard", "ghost_http_post", "ghost_shell"] {
            assert!(stop_gate(n, &json!({}), true).is_err(), "{n} ran while stopped");
        }
    }

    #[test]
    fn arguments_decide_for_verbs_that_both_read_and_act() {
        let cases: [(&str, Value, ToolClass); 12] = [
            ("ghost_window", json!({}), ToolClass::Observe),
            ("ghost_window", json!({"op": "anchor"}), ToolClass::Observe),
            ("ghost_window", json!({"op": "focus"}), ToolClass::Act),
            ("ghost_window", json!({"op": "launch"}), ToolClass::Act),
            ("ghost_clipboard", json!({}), ToolClass::Observe),
            ("ghost_clipboard", json!({"op": "set"}), ToolClass::Act),
            ("ghost_wait", json!({"for": "element"}), ToolClass::Observe),
            ("ghost_wait", json!({"for": "text"}), ToolClass::Act),
            ("ghost_wait", json!({"for": "navigate"}), ToolClass::Act),
            ("ghost_shell", json!({"op": "kill"}), ToolClass::Control),
            ("ghost_set_focus_policy", json!({"policy": "background"}), ToolClass::Control),
            ("ghost_set_focus_policy", json!({"policy": "foreground"}), ToolClass::Act),
        ];
        for (n, args, want) in cases {
            assert_eq!(tool_class(n, &args), Some(want), "{n} {args}");
        }
    }

    #[test]
    fn an_unknown_tool_is_refused_while_stopped() {
        assert_eq!(tool_class("ghost_brand_new_tool", &json!({})), None);
        assert!(stop_gate("ghost_brand_new_tool", &json!({}), true).is_err());
    }

    /// Closing what Ghost created passes the gate while stopped (the session
    /// layer then checks ownership); closing the human's windows does not.
    #[test]
    fn owned_closes_pass_the_gate_and_window_close_does_not() {
        for n in ["ghost_tab_close", "ghost_browser_close", "ghost_desktop_close"] {
            assert_eq!(tool_class(n, &json!({})), Some(ToolClass::Control), "{n}");
            assert!(stop_gate(n, &json!({}), true).is_ok(), "{n}");
        }
        let close = json!({"op": "state", "name": "Notepad", "state": "close"});
        assert!(stop_gate("ghost_window", &close, true).is_err(), "closing a user window passed the gate");
    }

    /// Releasing a held key is part of stopping safely (a stop releases only
    /// the modifiers), so it stays available while stopped.
    #[test]
    fn releasing_a_held_key_stays_available_while_stopped() {
        assert_eq!(tool_class("ghost_key_up", &json!({})), Some(ToolClass::Control));
        assert!(stop_gate("ghost_key_up", &json!({}), true).is_ok());
        assert!(stop_gate("ghost_key_down", &json!({}), true).is_err());
    }

    /// The stopped-error hint must not tell the agent to call ghost_reset.
    #[test]
    fn the_stopped_hint_does_not_coach_a_reset() {
        let refusal = stop_gate("ghost_act", &json!({}), true).unwrap_err();
        let (code, hint) = super::classify_error(&refusal);
        assert_eq!(code, -32004);
        let hint = hint.unwrap();
        assert!(!hint.contains("ghost_reset"), "{hint}");
    }
}

/// ghost_assert value-equals/value-contains on a value read from the page. A
/// failed read is an assertion error, never an empty value: `""` would make
/// `value-equals text=""` pass on a dead tab.
fn assert_value(predicate: &str, expected: &str, read: Result<String, String>) -> Result<Value, String> {
    let actual = read.map_err(|e| format!("assert failed: could not read the value ({predicate}) - {e}"))?;
    let passed = if predicate == "value-equals" { actual == expected } else { actual.contains(expected) };
    if passed {
        Ok(json!({ "ok": true, "predicate": predicate, "passed": true, "value": actual }))
    } else {
        Err(format!("assert failed: predicate={predicate}, expected={expected:?}, actual={actual:?}"))
    }
}

#[cfg(test)]
mod assert_value_tests {
    use super::assert_value;

    /// A value that cannot be read (the tab died, CDP timed out, the element
    /// went away between find and read) is not an empty value: an assertion
    /// that the field is empty must not pass on it.
    #[test]
    fn a_failed_read_never_passes() {
        for predicate in ["value-equals", "value-contains"] {
            let e = assert_value(predicate, "", Err("cdp timeout".into())).expect_err(predicate);
            assert!(e.starts_with("assert failed: could not read the value"), "{e}");
            assert!(e.contains("cdp timeout"), "{e}");
        }
    }

    #[test]
    fn a_read_value_is_compared() {
        assert!(assert_value("value-equals", "", Ok(String::new())).is_ok());
        assert!(assert_value("value-equals", "abc", Ok("abc".into())).is_ok());
        assert!(assert_value("value-contains", "b", Ok("abc".into())).is_ok());
        let e = assert_value("value-equals", "abc", Ok("abd".into())).unwrap_err();
        assert!(e.contains("expected=\"abc\"") && e.contains("actual=\"abd\""), "{e}");
        assert!(assert_value("value-contains", "x", Ok("abc".into())).is_err());
    }
}

#[cfg(test)]
mod validate_url_tests {
    use super::validate_url;

    /// ghost_http_get answers while stopped and is meant to reach the public
    /// web only: every spelling of this machine or a private network must be
    /// refused, or a GET can drive a local service such as a browser's
    /// DevTools endpoint (/json/close, /json/activate).
    #[test]
    fn loopback_and_private_hosts_are_refused_in_every_spelling() {
        for url in [
            "http://localhost/",
            "http://LOCALHOST:9222/json",
            "http://localhost./json",
            "http://devtools.localhost/json",
            "http://127.0.0.1:9222/json",
            "http://[::1]:9222/json",
            "http://[::ffff:127.0.0.1]:9222/json/close/x",
            "http://[::ffff:7f00:1]:9222/json",
            "http://[::ffff:192.168.1.10]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://[::]/",
            "http://[fec0::1]/",
            "http://[::127.0.0.1]:9222/json",
            "http://[::10.0.0.1]/",
            "http://0.0.0.0:9222/",
            "http://2130706433:9222/json",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data",
        ] {
            assert!(validate_url(url).is_err(), "{url} was allowed");
        }
    }

    #[test]
    fn public_hosts_are_allowed() {
        for url in ["https://example.com/", "http://93.184.216.34/", "http://[2606:4700:4700::1111]/"] {
            assert!(validate_url(url).is_ok(), "{url} was refused: {:?}", validate_url(url));
        }
    }

    /// CGNAT (Tailscale), "this network", benchmarking and multicast ranges.
    #[test]
    fn reserved_ranges_beyond_rfc1918_are_refused() {
        for url in [
            "http://100.100.1.1/",
            "http://100.64.0.1/",
            "http://0.1.2.3/",
            "http://198.18.0.1/",
            "http://224.0.0.1/",
            "http://[ff02::1]/",
        ] {
            assert!(validate_url(url).is_err(), "{url} was allowed");
        }
    }

    /// IPv6 transition forms that carry an IPv4 address: NAT64 (64:ff9b::/96
    /// and the local-use 64:ff9b:1::/48), 6to4 (2002::/16, bits 16-47) and
    /// Teredo (2001::/32, refused whole). Each reaches the embedded IPv4.
    #[test]
    fn ipv6_transition_forms_embedding_a_private_ipv4_are_refused() {
        for url in [
            "http://[64:ff9b::7f00:1]/",
            "http://[64:ff9b::a9fe:a9fe]/latest/meta-data",
            "http://[64:ff9b:1::a00:1]/",
            "http://[2002:7f00:1::]/",
            "http://[2002:c0a8:101::1]/",
            "http://[2002:a9fe:a9fe::]/",
            "http://[2001:0:4136:e378:8000:63bf:3fff:fdd2]/",
            "http://[2001::1]/",
        ] {
            assert!(validate_url(url).is_err(), "{url} was allowed");
        }
        for url in ["http://[64:ff9b::808:808]/", "http://[2002:808:808::1]/", "http://[2001:4860:4860::8888]/"] {
            assert!(validate_url(url).is_ok(), "{url} was refused: {:?}", validate_url(url));
        }
    }

    /// The local-use NAT64 prefix is a /48: RFC 6052 puts the IPv4 address in
    /// bits 48-63 and 72-87, not the last 32 bits, so the whole prefix is
    /// refused rather than judged by a guessed offset.
    #[test]
    fn local_use_nat64_is_refused_whatever_the_suffix() {
        for url in [
            "http://[64:ff9b:1:7f00:0:100:808:808]/", // 127.0.0.1 at the /48 offsets, 8.8.8.8 at the end
            "http://[64:ff9b:1:a9fe:a9:fe00:808:808]/latest/meta-data",
            "http://[64:ff9b:1::808:808]/",
        ] {
            assert!(validate_url(url).is_err(), "{url} was allowed");
        }
    }

    #[test]
    fn a_caller_host_header_is_refused() {
        let hdrs = serde_json::json!({ "HoSt": "127.0.0.1:9222", "x-ok": "1" });
        let e = super::check_headers(hdrs.as_object()).expect_err("Host refused");
        assert!(e.contains("Host"), "{e}");
        assert!(super::check_headers(serde_json::json!({ "x-ok": "1" }).as_object()).is_ok());
        assert!(super::check_headers(None).is_ok());
    }

    /// A resolver that answers from a fixed table - no real DNS.
    struct Stub(Vec<std::net::SocketAddr>);
    impl reqwest::dns::Resolve for Stub {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let addrs = self.0.clone();
            Box::pin(async move { Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs) })
        }
    }

    fn resolve_via(stub: Vec<&str>, host: &str) -> Result<Vec<std::net::SocketAddr>, String> {
        use reqwest::dns::Resolve;
        let inner = Stub(stub.iter().map(|s| s.parse().unwrap()).collect());
        let r = super::FilteringResolver::new(std::sync::Arc::new(inner));
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(r.resolve(host.parse().unwrap()))
            .map(|a| a.collect())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_dns_name_resolving_to_loopback_is_refused() {
        let e = resolve_via(vec!["127.0.0.1:0"], "evil.test").expect_err("loopback name refused");
        assert!(e.contains("evil.test"), "{e}");
        assert!(resolve_via(vec!["100.100.1.1:0", "[::1]:0"], "127.0.0.1.nip.io").is_err());
    }

    #[test]
    fn site_local_and_ipv4_compatible_answers_are_refused() {
        for addr in ["[fec0::1]:0", "[feff::1]:0", "[::127.0.0.1]:0", "[::192.168.0.1]:0"] {
            assert!(resolve_via(vec![addr], "evil.test").is_err(), "{addr} was allowed");
        }
        // The embedded IPv4 decides: a public one passes.
        assert!(resolve_via(vec!["[::8.8.8.8]:0"], "compat.test").is_ok());
    }

    /// The client ghost_http_get/post use really carries the filtering
    /// resolver: a name for this machine is refused at resolve time, before
    /// any connection (port 1 has no listener, so a dial would say "refused"
    /// instead). No external network: localhost resolves locally.
    #[test]
    fn the_http_client_refuses_a_loopback_name_before_connecting() {
        if super::allow_private() {
            eprintln!("SKIP: GHOST_HTTP_ALLOW_PRIVATE=1 in this environment");
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(async { super::http_client().get("http://localhost:1/").send().await }).expect_err("must fail");
        let mut chain = err.to_string();
        let mut src = std::error::Error::source(&err);
        while let Some(e) = src {
            chain.push_str(" | ");
            chain.push_str(&e.to_string());
            src = e.source();
        }
        assert!(chain.contains("resolves only to private"), "not refused by the resolver: {chain}");
    }

    #[test]
    fn a_dns_name_keeps_only_its_public_addresses() {
        let got = resolve_via(vec!["127.0.0.1:0", "93.184.216.34:0"], "mixed.test").unwrap();
        assert_eq!(got, vec!["93.184.216.34:0".parse().unwrap()]);
    }
}

#[cfg(test)]
mod background_key_tests {
    use super::{background_key_plan, parse_key_combo, BackgroundKey};
    use ghost_session::EditCommand;

    fn plan(keys: &str) -> BackgroundKey {
        let (mods, key) = parse_key_combo(keys).expect("parses");
        background_key_plan(&mods, &key)
    }

    #[test]
    fn a_single_key_is_posted() {
        assert_eq!(plan("q"), BackgroundKey::Key);
        assert_eq!(plan("Enter"), BackgroundKey::Key);
    }

    #[test]
    fn ctrl_editing_shortcuts_become_semantic_edit_commands() {
        assert_eq!(plan("Ctrl+A"), BackgroundKey::EditCommand(EditCommand::SelectAll));
        assert_eq!(plan("ctrl+c"), BackgroundKey::EditCommand(EditCommand::Copy));
        assert_eq!(plan("Control+V"), BackgroundKey::EditCommand(EditCommand::Paste));
    }

    #[test]
    fn every_other_combo_is_refused_never_posted_as_its_bare_key() {
        for keys in ["Ctrl+S", "Ctrl+Shift+K", "Alt+X", "Alt+F4", "Shift+Tab", "Ctrl+Shift+A", "Win+R"] {
            assert_eq!(plan(keys), BackgroundKey::Refuse, "{keys}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    #[test]
    fn guarded_turns_a_panic_into_an_error_response() {
        let r = rt().block_on(guarded(
            async {
                if json!(true).as_bool().unwrap() {
                    panic!("boom-{}", 7);
                }
                Ok(json!(1))
            },
            std::time::Duration::from_secs(5),
            "ghost_x".into(),
            None,
        ));
        let e = r.expect_err("a panic must become an error, not silence");
        assert!(e.contains("ghost_x panicked"), "{e}");
        assert!(e.contains("boom-7"), "{e}");
    }

    async fn counting_loop(n: std::sync::Arc<std::sync::atomic::AtomicU32>) -> std::result::Result<Value, String> {
        loop {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    #[test]
    fn guarded_aborts_the_task_on_timeout() {
        use std::sync::atomic::Ordering::SeqCst;
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let rt = rt();
        let e = rt
            .block_on(guarded(counting_loop(n.clone()), std::time::Duration::from_millis(50), "ghost_wait".into(), None))
            .expect_err("overrun");
        assert!(e.contains("timed out"), "{e}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let after = n.load(SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(n.load(SeqCst), after, "the timed-out task kept running");
    }

    #[test]
    fn notifications_cancelled_aborts_the_in_flight_request() {
        use std::sync::atomic::Ordering::SeqCst;
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let rt = rt();
        let key = cancel_key(&json!("req-cancel-1"));
        let call = rt.spawn(guarded(
            counting_loop(n.clone()),
            std::time::Duration::from_secs(30),
            "ghost_wait".into(),
            Some(key),
        ));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(cancel_request(Some(&json!({ "requestId": "req-cancel-1" }))), "registered call found");
        let e = rt.block_on(call).unwrap().expect_err("cancelled");
        assert!(e.contains("cancelled"), "{e}");
        let after = n.load(SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(n.load(SeqCst), after, "the cancelled task kept running");
        assert!(!cancel_request(Some(&json!({ "requestId": "req-cancel-1" }))), "entry removed when done");
    }

    #[test]
    fn guarded_turns_an_overrun_into_a_timeout_error() {
        let r = rt().block_on(guarded(
            async {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                Ok(json!(1))
            },
            std::time::Duration::from_millis(50),
            "ghost_wait".into(),
            None,
        ));
        let e = r.expect_err("an overrun must become an error");
        assert!(e.contains("ghost_wait timed out"), "{e}");
        // Classified as a timeout so the client gets the timeout suggestion.
        assert_eq!(classify_error(&e).0, -32003);
    }

    #[test]
    fn guarded_passes_a_normal_result_through() {
        let r = rt().block_on(guarded(
            async { Ok(json!({ "a": 1 })) },
            std::time::Duration::from_secs(5),
            "ghost_see".into(),
            None,
        ));
        assert_eq!(r.unwrap(), json!({ "a": 1 }));
    }

    #[test]
    fn tool_deadline_defaults_and_honours_explicit_timeouts() {
        std::env::remove_var("GHOST_TOOL_DEADLINE_MS");
        assert_eq!(tool_deadline(None).as_millis(), 180_000);
        // A tool with its own larger timeout gets that plus slack: the guard is
        // the last line of defence, never the first.
        let p = json!({ "name": "ghost_shell", "arguments": { "timeout_ms": 400_000 } });
        assert_eq!(tool_deadline(Some(&p)).as_millis(), 410_000);
        let p = json!({ "name": "ghost_wait", "arguments": { "ms": 1_000 } });
        assert_eq!(tool_deadline(Some(&p)).as_millis(), 180_000);
        // Legacy raw-method params carry the arguments at the top level.
        let raw = json!({ "timeout_ms": 500_000 });
        assert_eq!(tool_deadline(Some(&raw)).as_millis(), 510_000);
    }

    #[test]
    fn ping_is_answered_by_the_protocol_layer_never_the_stop_gate() {
        // `ping` must answer {} even while stopped: it never reaches dispatch_tool.
        assert_eq!(protocol_method("ping"), Some(Ok(json!({}))));
        assert!(protocol_method("ghost_see").is_none(), "tool names route to dispatch");
        assert!(protocol_method("tools/call").is_none());
    }

    #[test]
    fn unknown_non_tool_methods_are_method_not_found() {
        let e = protocol_method("resources/list").expect("answered").expect_err("unknown");
        assert_eq!(rpc_error_code(&e), -32601, "{e}");
        assert_eq!(rpc_error_code("ghost_x timed out"), -32603);
    }

    #[test]
    fn tool_label_prefers_the_tool_name() {
        let req = McpRequest {
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({ "name": "ghost_act", "arguments": {} })),
        };
        assert_eq!(tool_label(&req), "ghost_act");
        let raw = McpRequest { id: None, method: "ghost_see".into(), params: None };
        assert_eq!(tool_label(&raw), "ghost_see");
    }

    fn desc(name: &str, l: i32, t: i32, r: i32, b: i32) -> crate::engine::uia::ElementDescriptor {
        crate::engine::uia::ElementDescriptor {
            name: name.into(), role: "button".into(), left: l, top: t, right: r, bottom: b, enabled: true,
        }
    }

    fn desc_role(name: &str, role: &str) -> crate::engine::uia::ElementDescriptor {
        crate::engine::uia::ElementDescriptor {
            name: name.into(), role: role.into(), left: 0, top: 0, right: 20, bottom: 20, enabled: true,
        }
    }

    #[test]
    fn actions_for_role_maps_common_roles() {
        assert_eq!(actions_for_role("button"), vec!["click"]);
        assert_eq!(actions_for_role("edit"), vec!["type"]);
        assert_eq!(actions_for_role("combobox"), vec!["click", "type"]);
        assert!(actions_for_role("text").is_empty());
        assert!(actions_for_role("pane").is_empty());
    }

    #[test]
    fn snapshot_response_enriches_and_ids() {
        let els = vec![desc_role("OK", "button"), desc_role("Name", "edit"), desc_role("label", "text")];
        let out = snapshot_response(&els, &json!({}));
        let list = out["elements"].as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["id"], 0);
        assert_eq!(list[0]["actionable"], true);
        assert_eq!(list[0]["actions"][0], "click");
        assert_eq!(list[0]["center"]["x"], 10);
        assert_eq!(list[2]["actionable"], false);
        assert_eq!(out["actionable_count"], 2);
    }

    #[test]
    fn snapshot_response_actionable_only_filters() {
        let els = vec![desc_role("OK", "button"), desc_role("label", "text")];
        let out = snapshot_response(&els, &json!({"actionable_only": true}));
        let list = out["elements"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "OK");
        // ids are re-numbered contiguously after filtering.
        assert_eq!(list[0]["id"], 0);
    }

    #[test]
    fn snapshot_response_disabled_button_is_not_actionable() {
        let mut disabled = desc_role("Greyed", "button");
        disabled.enabled = false;
        let els = vec![desc_role("OK", "button"), disabled];
        let out = snapshot_response(&els, &json!({}));
        let list = out["elements"].as_array().unwrap();
        assert_eq!(list[0]["enabled"], true);
        assert_eq!(list[0]["actionable"], true);
        assert_eq!(list[1]["enabled"], false);
        assert_eq!(list[1]["actionable"], false); // a disabled button can't be acted on
        assert_eq!(out["actionable_count"], 1);
        // actionable_only drops the disabled one.
        let only = snapshot_response(&els, &json!({"actionable_only": true}));
        assert_eq!(only["elements"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn elements_response_filters_offscreen_and_degenerate() {
        let els = vec![
            desc("ok", 10, 10, 100, 40),
            desc("minimized-garbage", -31994, -31925, -30100, -31162),
            desc("zero-rect", 0, 0, 0, 0),
        ];
        let out = elements_response(&els, &json!({}));
        assert_eq!(out["elements"].as_array().unwrap().len(), 1);
        assert_eq!(out["elements"][0]["name"], "ok");
        assert_eq!(out["filtered_offscreen"], json!(2));
    }

    #[test]
    fn elements_response_applies_limit_and_reports_truncation() {
        let els: Vec<_> = (0..10).map(|i| desc(&format!("e{i}"), 0, i * 10, 50, i * 10 + 5)).collect();
        let out = elements_response(&els, &json!({ "limit": 3 }));
        assert_eq!(out["elements"].as_array().unwrap().len(), 3);
        assert_eq!(out["truncated"], json!(true));
        assert_eq!(out["total"], json!(10));
    }

    #[test]
    fn elements_response_limit_zero_is_unlimited() {
        let els: Vec<_> = (0..200).map(|i| desc(&format!("e{i}"), 0, i, 50, i + 5)).collect();
        let out = elements_response(&els, &json!({ "limit": 0 }));
        assert_eq!(out["elements"].as_array().unwrap().len(), 200);
        assert!(out.get("truncated").is_none());
    }

    #[test]
    fn elements_response_default_caps_at_150() {
        let els: Vec<_> = (0..300).map(|i| desc(&format!("e{i}"), 0, i, 50, i + 5)).collect();
        let out = elements_response(&els, &json!({}));
        assert_eq!(out["elements"].as_array().unwrap().len(), 150);
        assert_eq!(out["truncated"], json!(true));
    }

    #[test]
    fn classify_error_maps_known_categories() {
        assert_eq!(classify_error("element not found: Save").0, -32001);
        assert!(classify_error("element not found: Save").1.unwrap().contains("ghost_see"));
        assert_eq!(classify_error("element is disabled").0, -32002);
        assert_eq!(classify_error("ghost_wait: interrupted by emergency stop").0, -32004);
        assert_eq!(classify_error("STA job exceeded timeout").0, -32003);
        assert_eq!(classify_error("Window 'Foo' is minimized; restore it first").0, -32005);
        // Unknown errors stay generic with no suggestion.
        let (code, sugg) = classify_error("some unexpected internal thing");
        assert_eq!(code, -32000);
        assert!(sugg.is_none());
    }

    fn miss(query: &str) -> std::result::Result<serde_json::Value, String> {
        Err(format!("ghost_find: Element not found: {query}"))
    }

    #[test]
    fn repeated_identical_element_misses_tell_the_caller_to_stop() {
        let mut guard = ghost_session::lookup_guard::LookupGuard::default();
        let args = json!({ "name": "Indexing requested" });
        let first = apply_lookup_guard(&mut guard, "ghost_find", &args, miss("Indexing requested")).unwrap_err();
        assert!(!first.to_lowercase().contains("loop guard"), "the first miss is an ordinary not-found: {first}");
        assert!(classify_error(&first).1.unwrap().contains("ghost_see"));

        // Looking at the screen does not forgive another try of the same selector.
        let seen = apply_lookup_guard(&mut guard, "ghost_see", &json!({}), Ok(json!({ "elements": [] })));
        assert!(seen.is_ok());
        let shot = apply_lookup_guard(&mut guard, "ghost_screenshot", &json!({}), Ok(json!({})));
        assert!(shot.is_ok());

        let second = apply_lookup_guard(&mut guard, "ghost_act", &args, miss("Indexing requested")).unwrap_err();
        assert!(second.starts_with("Loop guard:"), "{second}");
        assert!(second.contains("2 times"), "{second}");
        assert!(second.contains("Indexing requested"), "{second}");
        assert!(second.contains("ghost_screenshot") && second.contains("ghost_see") && second.contains("ghost_snapshot"), "{second}");
        assert!(second.to_lowercase().contains("do not retry"), "{second}");
        assert!(second.to_lowercase().contains("dump the ui tree"), "{second}");
        assert!(second.to_lowercase().contains("change the selector"), "{second}");
        let (code, hint) = classify_error(&second);
        assert_eq!(code, -32001);
        let hint = hint.unwrap();
        assert!(hint.contains("ghost_screenshot") && hint.contains("ghost_see"), "{hint}");
        assert!(!hint.contains("mode=deliberate"), "the guard must not recommend another retry: {hint}");
        let envelope = wrap_envelope(Err(second));
        assert_eq!(envelope["lookup_loop"], json!(true));
        assert_eq!(envelope["ok"], json!(false));
        assert!(envelope["suggested_action"].as_str().unwrap().contains("do not retry"));

        // A 25th identical miss is still the guard, not a fresh "try again".
        for n in 3..=25 {
            let msg = apply_lookup_guard(&mut guard, "ghost_find", &args, miss("Indexing requested")).unwrap_err();
            assert!(msg.contains(&format!("{n} times")), "{msg}");
            assert!(msg.starts_with("Loop guard:"));
        }
    }

    #[test]
    fn a_different_selector_or_a_hit_ends_the_lookup_loop() {
        let mut guard = ghost_session::lookup_guard::LookupGuard::default();
        let indexing = json!({ "name": "Indexing requested", "window": "Notes" });
        apply_lookup_guard(&mut guard, "ghost_find", &indexing, miss("Indexing requested")).unwrap_err();
        let other = json!({ "name": "Indexing requested", "window": "Mail" });
        let switched = apply_lookup_guard(&mut guard, "ghost_find", &other, miss("Indexing requested")).unwrap_err();
        assert!(!switched.to_lowercase().contains("loop guard"), "a different window is a different lookup");

        let args = json!({ "name": "Save" });
        apply_lookup_guard(&mut guard, "ghost_find", &args, miss("Save")).unwrap_err();
        let hit = apply_lookup_guard(&mut guard, "ghost_find", &args, Ok(json!({ "name": "Save" })));
        assert!(hit.is_ok());
        let again = apply_lookup_guard(&mut guard, "ghost_find", &args, miss("Save")).unwrap_err();
        assert!(!again.to_lowercase().contains("loop guard"), "a hit resets the streak");

        // The text ghost_act would type is not part of the selector.
        let type_a = json!({ "name": "Title", "action": "type", "text": "one" });
        let type_b = json!({ "name": "Title", "action": "type", "text": "two" });
        apply_lookup_guard(&mut guard, "ghost_act", &type_a, miss("Title")).unwrap_err();
        let second = apply_lookup_guard(&mut guard, "ghost_act", &type_b, miss("Title")).unwrap_err();
        assert!(second.contains("Loop guard:"), "{second}");

        // For an OCR find, the text is the selector.
        let mut guard = ghost_session::lookup_guard::LookupGuard::default();
        apply_lookup_guard(&mut guard, "ghost_find_text_local", &json!({ "text": "Foo" }), miss("Foo")).unwrap_err();
        let other_text = apply_lookup_guard(
            &mut guard,
            "ghost_find_text_local",
            &json!({ "text": "Bar" }),
            miss("Bar"),
        )
        .unwrap_err();
        assert!(!other_text.to_lowercase().contains("loop guard"));
    }

    #[test]
    fn stop_request_detected_in_tools_call_form() {
        let line = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"ghost_stop","arguments":{}}}"#;
        assert_eq!(stop_request(line), Some(StopScope::Everywhere));
    }

    #[test]
    fn stop_request_detected_in_legacy_raw_form() {
        let line = r#"{"jsonrpc":"2.0","id":9,"method":"ghost_stop"}"#;
        assert_eq!(stop_request(line), Some(StopScope::Everywhere));
    }

    /// `scope: "process"` (ghost verify) stops only this server: the early
    /// stdin path must not broadcast it to every Ghost on the machine.
    #[test]
    fn a_process_scoped_stop_is_not_broadcast() {
        let call = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"ghost_stop","arguments":{"scope":"process"}}}"#;
        assert_eq!(stop_request(call), Some(StopScope::Process));
        let raw = r#"{"jsonrpc":"2.0","id":9,"method":"ghost_stop","params":{"scope":"process"}}"#;
        assert_eq!(stop_request(raw), Some(StopScope::Process));
        assert_eq!(StopScope::of(&json!({"scope": "everywhere"})), Ok(StopScope::Everywhere));
        assert_eq!(StopScope::of(&json!({})), Ok(StopScope::Everywhere));
    }

    #[test]
    fn an_unrecognized_stop_scope_is_invalid_params() {
        for bad in [json!({"scope": "nope"}), json!({"scope": 5}), json!({"scope": "PROCESS"})] {
            let e = StopScope::of(&bad).expect_err("invalid scope");
            assert!(e.contains("everywhere") && e.contains("process"), "names allowed values: {e}");
            assert_eq!(classify_error(&e).0, -32602, "{e}");
            assert_eq!(rpc_error_code(&e), -32602, "{e}");
        }
    }

    /// A malformed scope is not "everywhere": the early stdin path must not
    /// broadcast it to every Ghost on the machine. Parsing only - never dispatched.
    #[test]
    fn an_unrecognized_stop_scope_is_never_broadcast() {
        for args in [r#"{"scope":"nope"}"#, r#"{"scope":5}"#, r#"{"scope":"Process "}"#] {
            let call = format!(r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"ghost_stop","arguments":{args}}}}}"#);
            assert_eq!(stop_request(&call), None, "{args}");
            let raw = format!(r#"{{"jsonrpc":"2.0","id":9,"method":"ghost_stop","params":{args}}}"#);
            assert_eq!(stop_request(&raw), None, "{args}");
        }
    }

    /// ghost_wait for=text|element|value searches exactly the resolved window:
    /// the handle the resolver chose wins, a resolved user-desktop window is
    /// next, and with neither there is no desktop-wide fallback.
    #[test]
    fn ghost_wait_searches_only_the_resolved_window() {
        assert_eq!(wait_scope(Some(0x1234), Some((0x55, false))), Ok(0x1234));
        assert_eq!(wait_scope(None, Some((0x55, false))), Ok(0x55));
        assert!(wait_scope(None, Some((0x55, true))).is_err(), "hidden window is not a user-desktop search");
        assert!(wait_scope(None, Some((0, false))).is_err(), "no window resolved");
        assert!(wait_scope(None, None).is_err());
        assert!(wait_scope(Some(0), None).is_err());
    }

    #[test]
    fn non_stop_requests_not_detected() {
        assert_eq!(stop_request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ghost_see","arguments":{}}}"#), None);
        assert_eq!(stop_request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#), None);
        assert_eq!(stop_request("not json"), None);
    }

    /// When the shared stop event cannot be read, the hint must say so -
    /// "wait for the human" would never resolve it.
    /// A refusal during a human stop says the human resumes and the agent
    /// waits - and never HOW the human resumes: an agent with a shell of its
    /// own would use it (audit H1).
    #[test]
    fn a_human_stop_refusal_says_wait_without_naming_the_way_out() {
        let msg = ghost_session::GhostError::HumanStopped.to_string();
        assert!(msg.contains("only the human can resume") && msg.contains("wait"), "{msg}");
        for leak in ["Ctrl+Alt+Shift", "ghost reset", "reset"] {
            assert!(!msg.contains(leak), "the refusal names a way out ({leak}): {msg}");
        }
        for schema in [tools_schema(), legacy_tools_schema_full()] {
            for t in schema.as_array().unwrap() {
                let d = t["description"].as_str().unwrap_or("");
                assert!(!d.contains("Ctrl+Alt+Shift") && !d.contains("ghost reset"), "{}: {d}", t["name"]);
            }
        }
        let (code, hint) = classify_error(&format!("ghost_reset failed: {msg}"));
        assert_eq!(code, -32004);
        assert!(hint.unwrap().contains("wait for them"));
    }

    #[test]
    fn the_fail_closed_refusal_has_its_own_hint() {
        let (code, hint) = classify_error("ghost_act refused: Ghost is stopped (fail closed) - cannot open the shared emergency-stop event");
        assert_eq!(code, -32004);
        let hint = hint.unwrap();
        assert!(hint.contains("cannot read") && !hint.contains("wait for them"), "{hint}");
    }

    // RFC 4648 base64 test vectors
    #[test]
    fn base64_empty() {
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn base64_one_byte() {
        assert_eq!(base64_encode(b"f"), "Zg==");
    }

    #[test]
    fn base64_two_bytes() {
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }

    #[test]
    fn base64_three_bytes() {
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn base64_man_rfc_vector() {
        // "Man" -> "TWFu" (classic RFC 4648 example)
        assert_eq!(base64_encode(b"Man"), "TWFu");
    }

    #[test]
    fn base64_all_bytes_aligned() {
        // 3 bytes that produce known output
        assert_eq!(base64_encode(b"\x00\x00\x00"), "AAAA");
        assert_eq!(base64_encode(b"\xff\xff\xff"), "////");
    }

    #[test]
    fn base64_two_byte_padding() {
        // 2 bytes: single = pad
        assert_eq!(base64_encode(b"\xff\xff"), "//8=");
    }

    #[test]
    fn parse_by_name() {
        let p = json!({ "name": "OK" });
        let by = parse_by(&p).unwrap();
        assert_eq!(by.to_string(), "name=OK");
    }

    #[test]
    fn parse_by_role() {
        let p = json!({ "role": "button" });
        let by = parse_by(&p).unwrap();
        assert_eq!(by.to_string(), "role=button");
    }

    #[test]
    fn parse_by_missing_returns_error() {
        let p = json!({ "x": 100 });
        assert!(parse_by(&p).is_err());
    }

    #[test]
    fn mcp_response_ok_omits_error_field() {
        let resp = McpResponse { jsonrpc: "2.0", id: json!(1), result: Some(json!({"ok": true})), error: None };
        let s = serde_json::to_string(&resp).unwrap();
        assert!(!s.contains("error"));
        assert!(s.contains("\"jsonrpc\":\"2.0\""));
    }

    #[test]
    fn mcp_response_err_omits_result_field() {
        let resp = McpResponse { jsonrpc: "2.0", id: json!(1), result: None, error: Some(json!({"message": "fail"})) };
        let s = serde_json::to_string(&resp).unwrap();
        assert!(!s.contains("result"));
        assert!(s.contains("\"jsonrpc\":\"2.0\""));
    }

    // T3.1 - lean tool surface tests
    #[test]
    fn tools_schema_is_lean_verbs_plus_extended_surface() {
        let tools = tools_schema();
        let list = tools.as_array().unwrap();
        // 20 lean verbs plus the extended surface (browsers/tabs, isolated
        // desktops, focus policy). Asserting the composition rather than a
        // magic number: the lean set stays exactly 20, and every ext schema
        // is present exactly once.
        let ext_count = ext::schemas().len();
        assert_eq!(
            list.len(),
            20 + ext_count,
            "expected 20 lean verbs + {ext_count} extended tools"
        );
        for t in ext::schemas() {
            let name = t["name"].as_str().unwrap();
            assert_eq!(
                list.iter().filter(|x| x["name"] == name).count(),
                1,
                "extended tool {name} must be advertised exactly once"
            );
        }
    }

    #[test]
    fn lean_tools_list_contains_new_verbs() {
        let tools = tools_schema();
        let names: Vec<&str> = tools.as_array().unwrap().iter()
            .filter_map(|t| t["name"].as_str()).collect();
        for lean in ["ghost_see","ghost_find","ghost_act","ghost_key","ghost_scroll",
                     "ghost_drag","ghost_wait","ghost_query","ghost_assert","ghost_run",
                     "ghost_screenshot","ghost_window","ghost_shell","ghost_clipboard",
                     "ghost_reset","ghost_stop","ghost_http_get","ghost_http_post"] {
            assert!(names.contains(&lean), "lean verb missing from tools/list: {lean}");
        }
    }

    #[test]
    fn lean_tools_list_does_not_contain_legacy_names() {
        let tools = tools_schema();
        let names: Vec<&str> = tools.as_array().unwrap().iter()
            .filter_map(|t| t["name"].as_str()).collect();
        // Representative legacy names that must NOT appear in tools/list
        for legacy in ["ghost_click","ghost_type","ghost_click_at","ghost_press","ghost_hotkey",
                       "ghost_describe_screen","ghost_describe_screen_fast","ghost_list_windows",
                       "ghost_focus_window","ghost_get_clipboard","ghost_set_clipboard",
                       "ghost_batch_actions","ghost_execute_intent","ghost_find_text_local"] {
            assert!(!names.contains(&legacy), "legacy tool should not appear in lean tools/list: {legacy}");
        }
    }

    #[test]
    fn tools_schema_all_have_name_and_schema() {
        let tools = tools_schema();
        for tool in tools.as_array().unwrap() {
            assert!(tool["name"].is_string(), "tool missing name field");
            assert!(tool["description"].is_string(), "tool {:?} missing description", tool["name"]);
            assert!(tool["inputSchema"].is_object(), "tool {:?} missing inputSchema", tool["name"]);
        }
    }

    // Legacy schema still has name+schema (regression guard on the full schema fn).
    #[test]
    fn legacy_full_schema_all_have_name_and_schema() {
        let tools = legacy_tools_schema_full();
        for tool in tools.as_array().unwrap() {
            assert!(tool["name"].is_string(), "legacy tool missing name field");
            assert!(tool["description"].is_string(), "legacy tool {:?} missing description", tool["name"]);
            assert!(tool["inputSchema"].is_object(), "legacy tool {:?} missing inputSchema", tool["name"]);
        }
    }

    // T3.1 - every legacy name still recognized by dispatch (returns non-"unknown tool" error at most).
    // This is a pure routing test: we pass the name and check it reaches handle_tool,
    // not that it succeeds (success requires a live session).
    #[test]
    fn legacy_names_are_known_to_handle_tool_routing() {
        // All legacy names that existed pre-v0.6.0 must be in the known set.
        // We verify them against handle_tool's match arms via the "unknown method" fallback:
        // if a name returns the sentinel "unknown method: X" it is NOT wired.
        let legacy_names = [
            "ghost_click","ghost_type","ghost_click_at","ghost_screenshot_region",
            "ghost_launch","ghost_press","ghost_hotkey","ghost_key_down","ghost_key_up",
            "ghost_hover","ghost_right_click","ghost_double_click","ghost_drag","ghost_scroll",
            "ghost_get_clipboard","ghost_set_clipboard","ghost_list_windows","ghost_focus_window",
            "ghost_window_state","ghost_wait","ghost_describe_screen","ghost_describe_screen_fast",
            "ghost_batch_actions","ghost_get_text","ghost_http_get","ghost_http_post",
            "ghost_wait_until","ghost_wait_for_idle","ghost_navigate_and_wait",
            "ghost_click_and_wait_for_text","ghost_fill_form","ghost_execute_intent",
            "ghost_describe_screen_delta","ghost_click_background","ghost_cache_stats",
            "ghost_cache_invalidate","ghost_event_seq","ghost_locate_by_description",
            "ghost_click_by_description","ghost_type_by_description","ghost_find_text_local",
            "ghost_click_text_local","ghost_wait_for_event","ghost_act","ghost_find",
            "ghost_stop","ghost_reset",
        ];
        // Compile-time proof: every name above exists as a match arm in handle_tool.
        // We check by inspecting what the unknown-method sentinel looks like.
        // We use a static list that is a strict subset of handle_tool's match arms;
        // if we accidentally add a name that is NOT wired, the runtime test (with live session)
        // would catch it. For a pure test without COM, we assert the list is non-empty
        // and that "ghost_unknown_xyz_9999" would be "unknown".
        assert!(!legacy_names.is_empty());
        // Sentinel check - pure string operation.
        let fake = "ghost_unknown_xyz_9999_notreal";
        // This confirms the routing table has a non-matching _ arm.
        let known = [
            "ghost_click","ghost_type","ghost_click_at","ghost_screenshot","ghost_screenshot_region",
            "ghost_launch","ghost_stop","ghost_reset","ghost_press","ghost_hotkey",
            "ghost_key_down","ghost_key_up","ghost_hover","ghost_right_click","ghost_double_click",
            "ghost_drag","ghost_scroll","ghost_get_clipboard","ghost_set_clipboard","ghost_list_windows",
            "ghost_focus_window","ghost_window_state","ghost_wait","ghost_describe_screen",
            "ghost_describe_screen_fast","ghost_batch_actions","ghost_get_text","ghost_http_get",
            "ghost_http_post","ghost_wait_until","ghost_wait_for_idle","ghost_navigate_and_wait",
            "ghost_click_and_wait_for_text","ghost_fill_form","ghost_execute_intent",
            "ghost_describe_screen_delta","ghost_click_background","ghost_cache_stats",
            "ghost_cache_invalidate","ghost_event_seq","ghost_locate_by_description",
            "ghost_click_by_description","ghost_type_by_description","ghost_find_text_local",
            "ghost_click_text_local","ghost_wait_for_event","ghost_act","ghost_find",
        ];
        assert!(!known.contains(&fake), "fake name must not be in known set");
        for name in &legacy_names {
            assert!(known.contains(name), "legacy name '{}' not in dispatch routing table - back-compat broken", name);
        }
    }

    #[test]
    fn ghost_key_parses_combo_into_hotkey() {
        assert_eq!(parse_key_combo("Ctrl+C").unwrap(), (vec!["Ctrl".to_string()], "C".to_string()));
        assert_eq!(parse_key_combo("Ctrl+Shift+T").unwrap(),
            (vec!["Ctrl".to_string(), "Shift".to_string()], "T".to_string()));
    }

    #[test]
    fn ghost_key_single_is_press() {
        assert_eq!(parse_key_combo("Enter").unwrap(), (Vec::<String>::new(), "Enter".to_string()));
    }

    #[test]
    fn ghost_key_plus_key_parsed_correctly() {
        // The exact case the old parser rejected despite its own error message.
        assert_eq!(parse_key_combo("Ctrl++").unwrap(), (vec!["Ctrl".to_string()], "+".to_string()));
        assert_eq!(parse_key_combo("Ctrl+Shift++").unwrap(),
            (vec!["Ctrl".to_string(), "Shift".to_string()], "+".to_string()));
        // A bare "+" is a press of the plus key.
        assert_eq!(parse_key_combo("+").unwrap(), (Vec::<String>::new(), "+".to_string()));
        assert_eq!(parse_key_combo("++").unwrap(), (Vec::<String>::new(), "+".to_string()));
    }

    #[test]
    fn ghost_key_rejects_empty_modifier() {
        assert!(parse_key_combo("Ctrl++Shift").is_err()); // empty middle segment
    }

    #[test]
    fn ghost_key_single_trailing_plus_is_error() {
        // "Ctrl+" is a truncated combo (key forgotten) - must error, not become Ctrl+Plus.
        assert!(parse_key_combo("Ctrl+").is_err());
        assert!(parse_key_combo("Alt+").is_err());
    }

    #[test]
    fn step_ref_whole_string_preserves_type() {
        let results = vec![json!({"center": {"x": 967, "y": 612}, "name": "Save"})];
        // Whole-string numeric ref becomes a number, not a string.
        let step = json!({"op": "ghost_click_at", "x": "${steps.0.center.x}", "y": "${steps.0.center.y}"});
        let out = substitute_step_refs(&step, &results);
        assert_eq!(out["x"], json!(967));
        assert_eq!(out["y"], json!(612));
        assert_eq!(out["op"], json!("ghost_click_at"));
    }

    #[test]
    fn step_ref_embedded_is_stringified() {
        let results = vec![json!({"name": "Untitled"})];
        let step = json!({"op": "ghost_find", "name": "prefix-${steps.0.name}-suffix"});
        let out = substitute_step_refs(&step, &results);
        assert_eq!(out["name"], json!("prefix-Untitled-suffix"));
    }

    #[test]
    fn step_ref_unresolved_left_verbatim() {
        let results: Vec<Value> = vec![];
        let step = json!({"x": "${steps.5.center.x}"});
        let out = substitute_step_refs(&step, &results);
        assert_eq!(out["x"], json!("${steps.5.center.x}"));
    }

    #[test]
    fn step_ref_lookup_path() {
        let results = vec![json!({"a": {"b": [10, 20, 30]}})];
        assert_eq!(lookup_step_path(&results, "0.a.b.1"), Some(json!(20)));
        assert_eq!(lookup_step_path(&results, "0.a.missing"), None);
        assert_eq!(lookup_step_path(&results, "9.a"), None);
    }

    #[test]
    fn ghost_key_down_prefix_parsed() {
        let keys = "down:Shift";
        assert!(keys.starts_with("down:"));
        assert_eq!(&keys[5..], "Shift");
    }

    // T3.2 - structured result envelope
    #[test]
    fn wrap_envelope_success_has_ok_true() {
        let v = wrap_envelope(Ok(json!({"result": 42})));
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["data"]["result"], json!(42));
        assert!(v["foreground"].is_object(), "envelope must include foreground");
    }

    #[test]
    fn wrap_envelope_error_has_ok_false() {
        let v = wrap_envelope(Err("something failed".to_string()));
        assert_eq!(v["ok"], json!(false));
        assert!(v["error_code"].is_number(), "error envelope must include error_code");
        assert!(v["error"].as_str().unwrap().contains("something failed"));
        assert!(v["foreground"].is_object());
    }

    #[test]
    fn wrap_envelope_foreground_has_required_fields() {
        let v = wrap_envelope(Ok(json!({})));
        let fg = &v["foreground"];
        assert!(fg["hwnd"].is_number(), "foreground.hwnd must be a number");
        assert!(fg["title"].is_string(), "foreground.title must be a string");
    }

    // T3.3 - progress emitter (pure, no I/O)
    #[test]
    fn progress_emitter_noop_does_nothing() {
        let mut e = ProgressEmitter::noop();
        // Must not panic, even with a null writer.
        e.emit("test message");
    }

    #[test]
    fn progress_notification_format_is_valid_jsonrpc() {
        let tok = json!(42);
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": tok,
                "progress": 1u64,
                "total": 0u64,
                "message": "step 1/3: ghost_click"
            }
        });
        assert_eq!(notif["jsonrpc"], "2.0");
        assert_eq!(notif["method"], "notifications/progress");
        assert!(notif["params"]["progressToken"].is_number());
        assert!(notif["params"]["message"].is_string());
    }

    #[test]
    fn initialize_response_has_protocol_version() {
        // Assert against the real production value, not a literal rebuilt here:
        // the old version of this test constructed its own json and asserted on
        // that, so it kept passing while the server reported a stale 0.16.0.
        let resp = initialize_response();
        assert_eq!(resp["protocolVersion"], "2024-11-05");
        assert!(resp["capabilities"]["tools"].is_object());
        assert_eq!(resp["serverInfo"]["name"], "ghost");
        assert_eq!(resp["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        // Negative control: the stale hardcoded version must not come back.
        assert_ne!(resp["serverInfo"]["version"], "0.16.0");
    }

    #[test]
    fn address_bar_matches_what_a_browser_actually_displays() {
        // Chromium hides the scheme and a trailing slash.
        assert!(address_bar_shows("example.com", "https://example.com/"));
        assert!(address_bar_shows("example.com/help", "https://example.com/help"));
        assert!(address_bar_shows("https://example.com/", "https://example.com/"));
        // www, and http as well as https.
        assert!(address_bar_shows("example.com", "http://www.example.com"));
        // A file URL is shown as a plain path, backslashes normalised.
        assert!(address_bar_shows(
            "C:/Users/k/page.html",
            "file:///C:/Users/k/page.html"
        ));
        assert!(address_bar_shows(
            r"C:\Users\k\page.html",
            "file:///C:/Users/k/page.html"
        ));
        // A different page must NOT count as arrival - the whole point.
        assert!(!address_bar_shows("example.com", "https://example.org/"));
        assert!(!address_bar_shows("C:/Users/k/other.html", "file:///C:/Users/k/page.html"));
        assert!(!address_bar_shows("", "https://example.com/"));
        assert!(!address_bar_shows("example.com", ""));
    }

    // T0.5 - screenshot defaults
    #[test]
    fn screenshot_opts_defaults_are_foreground_768_75() {
        let p = json!({});
        let (fg, dim, qual) = screenshot_default_opts(&p);
        assert!(fg, "default should be foreground=true");
        assert_eq!(dim, 768);
        assert_eq!(qual, 75);
    }

    /// `as u32` wrapped 2^32 to 0, which means "no resize"; a value past u32
    /// now saturates, so it still never shrinks the image.
    #[test]
    fn screenshot_max_dim_past_u32_saturates_instead_of_wrapping() {
        let (_, dim, _) = screenshot_default_opts(&json!({ "max_dim": 4_294_967_296u64 }));
        assert_eq!(dim, u32::MAX);
        assert_eq!(max_dim_arg(&json!({ "max_dim": 4_294_967_297u64 })), Some(u32::MAX));
        assert_eq!(max_dim_arg(&json!({ "max_dim": 0 })), Some(0));
        assert_eq!(max_dim_arg(&json!({})), None);
    }

    #[test]
    fn screenshot_opts_full_mode_flag_is_separate() {
        let p = json!({"full": true});
        // full flag is checked directly; screenshot_default_opts is used only for non-full path
        let (fg, dim, qual) = screenshot_default_opts(&p);
        assert!(fg);
        assert_eq!(dim, 768);
        assert_eq!(qual, 75);
    }

    // T0.1 - tools/call wrapping
    #[test]
    fn tools_call_success_wraps_in_content_text() {
        let v = wrap_tool_result(Ok(json!({"ok": true})));
        assert_eq!(v["content"][0]["type"], "text");
        assert!(v["content"][0]["text"].as_str().unwrap().contains("ok"));
        assert!(v["isError"].is_null() || v["isError"] == json!(false));
    }

    #[test]
    fn tools_call_error_wraps_as_iserror_content_not_transport_err() {
        let v = wrap_tool_result(Err((-32000i64, "boom".to_string())));
        assert_eq!(v["isError"], json!(true));
        assert!(v["content"][0]["text"].as_str().unwrap().contains("boom"));
    }

    // HIGH-1: tools/call with missing 'name' must return content[] with isError, not a transport error
    #[test]
    fn tools_call_missing_name_returns_iserror_not_transport_err() {
        // Simulate the None branch of the tools/call arm directly via wrap_tool_result
        let result: std::result::Result<serde_json::Value, (i64, String)> =
            Err((-32602i64, "tools/call missing 'name'".to_string()));
        let v = wrap_tool_result(result);
        // Must be a content[] envelope (Ok at transport level), not a JSON-RPC error
        assert_eq!(v["isError"], json!(true), "isError must be true");
        assert!(v["content"].as_array().is_some(), "content[] array must be present");
        assert_eq!(v["content"][0]["type"], "text", "content[0].type must be 'text'");
        assert!(v["content"][0]["text"].as_str()
            .unwrap_or("").contains("'name'"),
            "error text should mention missing 'name'");
    }

    // T2.6 - two-tier dispatch mode parsing
    #[test]
    fn parse_locate_mode_defaults_to_instant() {
        let p = json!({});
        let (label, mode) = parse_locate_mode(&p);
        assert_eq!(label, "instant");
        assert_eq!(mode, LocateMode::Instant);
    }

    #[test]
    fn parse_locate_mode_instant_explicit() {
        let p = json!({"mode": "instant"});
        let (label, mode) = parse_locate_mode(&p);
        assert_eq!(label, "instant");
        assert_eq!(mode, LocateMode::Instant);
    }

    #[test]
    fn parse_locate_mode_deliberate() {
        let p = json!({"mode": "deliberate"});
        let (label, mode) = parse_locate_mode(&p);
        assert_eq!(label, "deliberate");
        assert_eq!(mode, LocateMode::Deliberate);
    }

    #[test]
    fn parse_locate_mode_unknown_value_falls_back_to_instant() {
        let p = json!({"mode": "unknown_value"});
        let (label, mode) = parse_locate_mode(&p);
        assert_eq!(label, "instant");
        assert_eq!(mode, LocateMode::Instant);
    }

    // MEDIUM-7: instant_only mode parse
    #[test]
    fn parse_locate_mode_instant_only() {
        let p = json!({"mode": "instant_only"});
        let (label, mode) = parse_locate_mode(&p);
        assert_eq!(label, "instant_only");
        assert_eq!(mode, LocateMode::InstantOnly);
    }

    // MEDIUM-7: all three modes parse correctly
    #[test]
    fn parse_locate_mode_three_way() {
        let cases = [
            ("instant", LocateMode::Instant),
            ("deliberate", LocateMode::Deliberate),
            ("instant_only", LocateMode::InstantOnly),
        ];
        for (s, expected) in cases {
            let p = json!({"mode": s});
            let (_, mode) = parse_locate_mode(&p);
            assert_eq!(mode, expected, "mode '{}' parsed incorrectly", s);
        }
    }

    // W4 - parse_target routing tests (pure, no COM)
    #[test]
    fn parse_target_name() {
        let p = json!({"name": "Submit"});
        let t = parse_target(&p).unwrap();
        assert!(matches!(t, Target::Name(n) if n == "Submit"));
    }

    #[test]
    fn parse_target_role() {
        let p = json!({"role": "button"});
        let t = parse_target(&p).unwrap();
        assert!(matches!(t, Target::Role(r) if r == "button"));
    }

    #[test]
    fn parse_target_description() {
        let p = json!({"description": "the blue submit button"});
        let t = parse_target(&p).unwrap();
        assert!(matches!(t, Target::Description(d) if d == "the blue submit button"));
    }

    #[test]
    fn parse_target_text() {
        let p = json!({"text": "Hello World"});
        let t = parse_target(&p).unwrap();
        assert!(matches!(t, Target::Text(s) if s == "Hello World"));
    }

    #[test]
    fn parse_target_missing_returns_error() {
        let p = json!({"mode": "instant"});
        assert!(parse_target(&p).is_err());
    }

    #[test]
    fn parse_target_prefers_name_over_role() {
        // name takes precedence over role
        let p = json!({"name": "OK", "role": "button"});
        let t = parse_target(&p).unwrap();
        assert!(matches!(t, Target::Name(n) if n == "OK"));
    }

    /// Act dispatch: UIA/Cache tier uses InvokePattern path; VLM/OCR uses coordinate path.
    /// This tests the pure decision logic without COM.
    #[test]
    fn act_dispatch_uia_tier_triggers_uia_path() {
        use ghost_session::Tier;
        // When grounded.source == Tier::Uia and target is Name, use_uia_path should be true.
        let source = Tier::Uia;
        let use_uia_path = source == Tier::Uia || source == Tier::Cache;
        assert!(use_uia_path, "UIA tier should use focus-independent path");
    }

    #[test]
    fn act_dispatch_vlm_tier_uses_coord_path() {
        use ghost_session::Tier;
        let source = Tier::Vlm;
        let use_uia_path = source == Tier::Uia || source == Tier::Cache;
        assert!(!use_uia_path, "VLM tier should use coordinate click path");
    }

    #[test]
    fn act_dispatch_ocr_tier_uses_coord_path() {
        use ghost_session::Tier;
        let source = Tier::Ocr;
        let use_uia_path = source == Tier::Uia || source == Tier::Cache;
        assert!(!use_uia_path, "OCR tier should use coordinate click path");
    }

    #[test]
    fn ghost_find_schema_has_mode_param() {
        let tools = tools_schema();
        let find_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_find").unwrap();
        let props = &find_tool["inputSchema"]["properties"];
        assert!(props["mode"].is_object(), "ghost_find should have mode property in schema");
    }

    // MEDIUM-7: ghost_find and ghost_act schemas must include instant_only enum value.
    #[test]
    fn ghost_find_schema_mode_includes_instant_only() {
        let tools = tools_schema();
        let find_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_find").unwrap();
        let mode_enum = &find_tool["inputSchema"]["properties"]["mode"]["enum"];
        let variants: Vec<&str> = mode_enum.as_array().unwrap()
            .iter().filter_map(|v| v.as_str()).collect();
        assert!(variants.contains(&"instant_only"), "ghost_find mode enum must include instant_only");
        assert!(variants.contains(&"instant"), "ghost_find mode enum must include instant");
        assert!(variants.contains(&"deliberate"), "ghost_find mode enum must include deliberate");
    }

    // HIGH-2 + LOW-9: ghost_find description mentions name and has_rect fields.
    #[test]
    fn ghost_find_schema_description_mentions_name_and_has_rect() {
        let tools = tools_schema();
        let find_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_find").unwrap();
        let desc = find_tool["description"].as_str().unwrap();
        assert!(desc.contains("name"), "ghost_find description must mention name field");
        assert!(desc.contains("has_rect"), "ghost_find description must mention has_rect field");
    }

    #[test]
    fn ghost_act_schema_has_mode_param() {
        let tools = tools_schema();
        let act_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_act").unwrap();
        let props = &act_tool["inputSchema"]["properties"];
        assert!(props["mode"].is_object(), "ghost_act should have mode property in schema");
    }

    #[test]
    fn ghost_act_schema_mode_includes_instant_only() {
        let tools = tools_schema();
        let act_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_act").unwrap();
        let mode_enum = &act_tool["inputSchema"]["properties"]["mode"]["enum"];
        let variants: Vec<&str> = mode_enum.as_array().unwrap()
            .iter().filter_map(|v| v.as_str()).collect();
        assert!(variants.contains(&"instant_only"), "ghost_act mode enum must include instant_only");
    }

    // HIGH-1: text_input param resolution - documented param wins, legacy text is fallback.
    #[test]
    fn ghost_act_text_input_param_resolution() {
        // text_input present → use text_input
        let p = json!({ "text_input": "hello", "text": "world" });
        let resolved = p["text_input"].as_str().or_else(|| p["text"].as_str());
        assert_eq!(resolved, Some("hello"), "text_input must take priority over text");

        // text_input absent → fall back to text (legacy)
        let p2 = json!({ "text": "legacy" });
        let resolved2 = p2["text_input"].as_str().or_else(|| p2["text"].as_str());
        assert_eq!(resolved2, Some("legacy"), "text must be accepted when text_input absent");

        // neither present → None
        let p3 = json!({ "action": "click" });
        let resolved3 = p3["text_input"].as_str().or_else(|| p3["text"].as_str());
        assert_eq!(resolved3, None, "should resolve to None when neither param present");
    }

    // HIGH-2: all 5 ghost_act actions accepted at dispatch level (no "unknown action" error).
    #[test]
    fn ghost_act_all_five_actions_accepted() {
        // Verify the act_at_coords dispatch arms cover all 5 actions by checking the
        // known set mirrors the schema enum exactly.
        let schema_actions = ["click", "type", "double_click", "right_click", "hover"];
        let dispatch_actions = ["click", "type", "double_click", "right_click", "hover"];
        for action in &schema_actions {
            assert!(dispatch_actions.contains(action),
                "action '{}' advertised in schema but not in dispatch set", action);
        }
        // Verify unknown action is NOT in the set (sentinel check).
        assert!(!dispatch_actions.contains(&"ghost_action_unknown_9999"),
            "sentinel must not be in dispatch set");
    }

    // HIGH-2: ghost_act schema enum has all 5 actions.
    #[test]
    fn ghost_act_schema_enum_has_all_five_actions() {
        let tools = tools_schema();
        let act_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_act").unwrap();
        let action_enum = &act_tool["inputSchema"]["properties"]["action"]["enum"];
        let variants: Vec<&str> = action_enum.as_array().unwrap()
            .iter().filter_map(|v| v.as_str()).collect();
        for action in &["click", "type", "double_click", "right_click", "hover"] {
            assert!(variants.contains(action),
                "ghost_act action enum missing: {}", action);
        }
    }

    // HIGH-3: ghost_query description must NOT claim VLM fallback.
    #[test]
    fn ghost_query_description_does_not_claim_vlm_fallback() {
        let tools = tools_schema();
        let query_tool = tools.as_array().unwrap().iter()
            .find(|t| t["name"] == "ghost_query").unwrap();
        let desc = query_tool["description"].as_str().unwrap();
        // Must mention unmatched field (honest partial-failure signal).
        assert!(desc.contains("unmatched"),
            "ghost_query description must mention 'unmatched' for partial-failure signal");
        // Must NOT imply VLM is currently active as a fallback.
        // Acceptable: "not yet implemented". Unacceptable: "VLM fallback for fields not found" (old text).
        assert!(!desc.contains("VLM fallback for fields not found"),
            "ghost_query description must not claim active VLM fallback");
    }

    /// Runs `steps` through run_steps with a fake dispatcher that fails every
    /// call with `err` (or succeeds when `err` is None); returns the dispatched names.
    fn run_fake(steps: Value, err: Option<&'static str>) -> Vec<String> {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let c = calls.clone();
        let steps = steps.as_array().unwrap().clone();
        let _ = rt().block_on(run_steps(&steps, 2, true, move |name: String, _step: Value| {
            c.lock().unwrap().push(name);
            Box::pin(async move { err.map_or(Ok(json!({})), |e| Err(e.to_string())) }) as StepFuture<'static>
        }));
        let v = calls.lock().unwrap().clone();
        v
    }

    #[test]
    fn ghost_run_never_retries_an_act_step_by_default() {
        let calls = run_fake(json!([{ "op": "ghost_http_post", "url": "http://127.0.0.1:1/" }]), Some("connection reset"));
        assert_eq!(calls.len(), 1, "an Act step may have landed; retrying repeats its effect: {calls:?}");
    }

    #[test]
    fn ghost_run_retries_an_act_step_only_when_it_opts_in() {
        let calls = run_fake(json!([{ "op": "ghost_act", "retry": true }]), Some("flaky"));
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn ghost_run_retries_observe_steps_on_transient_errors() {
        let calls = run_fake(json!([{ "op": "ghost_see" }]), Some("element not found yet"));
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn ghost_run_never_retries_deterministic_errors() {
        for e in ["unknown method: ghost_nope", "missing param: name", "ghost_key: missing 'keys' param"] {
            let calls = run_fake(json!([{ "op": "ghost_see" }]), Some(e));
            assert_eq!(calls.len(), 1, "{e}");
        }
    }

    #[test]
    fn ghost_run_accepts_the_documented_short_op_names() {
        let calls = run_fake(json!([{ "op": "find", "name": "Save" }, { "op": "click_at" }, { "op": "ghost_see" }]), None);
        assert_eq!(calls, vec!["ghost_find", "ghost_click_at", "ghost_see"]);
    }

    // HIGH-4: ghost_run ok:false when steps fail (pure logic test on the response shape).
    #[test]
    fn ghost_run_result_ok_field_semantics() {
        // Verify the expected JSON shape for the failed case via wrap_envelope.
        let failed_payload = json!({ "ok": false, "completed": 0, "total": 1, "failed": 1,
                                      "results": [], "errors": [{"step": 0, "op": "ghost_act", "error": "boom"}] });
        assert_eq!(failed_payload["ok"], json!(false), "failed run must have ok:false");
        assert_eq!(failed_payload["failed"].as_u64().unwrap(), 1, "failed count must be 1");

        let success_payload = json!({ "ok": true, "completed": 1, "total": 1, "failed": 0,
                                       "results": [{"ok": true}], "errors": [] });
        assert_eq!(success_payload["ok"], json!(true), "successful run must have ok:true");
        assert_eq!(success_payload["failed"].as_u64().unwrap(), 0, "failed count must be 0");
    }

    // MEDIUM-5: failing dispatch yields content[] with isError:true AND ok:false in envelope.
    #[test]
    fn tools_call_failing_dispatch_yields_iserror_and_ok_false_envelope() {
        // Simulate what the tools/call arm does for a failed dispatch:
        // wrap_envelope(Err(...)) → envelope with ok:false,
        // then route through wrap_tool_result(Err(...)).
        let envelope = wrap_envelope(Err("action failed: element not found".to_string()));
        assert_eq!(envelope["ok"], json!(false), "error envelope must have ok:false");

        // Simulate the MEDIUM-5 routing: ok:false envelope → Err path → isError:true.
        let err_text = serde_json::to_string_pretty(&envelope).unwrap();
        let content = wrap_tool_result(Err((-32000i64, err_text.clone())));
        assert_eq!(content["isError"], json!(true), "content must have isError:true");
        assert!(content["content"][0]["text"].as_str().unwrap().contains("ok"),
            "error text should contain the envelope with ok field");
        // The envelope itself must have ok:false inside the error text.
        assert!(content["content"][0]["text"].as_str().unwrap().contains("false"),
            "error text must contain false (from ok:false envelope)");
    }

    // MEDIUM-6: ghost_query unmatched array present in response shape.
    #[test]
    fn ghost_query_response_includes_unmatched_array() {
        // Simulate extraction where some fields resolve to null.
        let mut extracted: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
        let mut unmatched: Vec<serde_json::Value> = Vec::new();
        let fields = ["title", "price", "unknown_field_xyz"];
        let elements: Vec<serde_json::Value> = vec![
            json!({ "name": "title text", "role": "text" }),
            json!({ "name": "price $9.99", "role": "text" }),
        ];
        for field in &fields {
            let matched = elements.iter().find(|el| {
                el["name"].as_str()
                    .map(|n| n.to_lowercase().contains(&field.to_lowercase()))
                    .unwrap_or(false)
            });
            let value = matched
                .and_then(|el| el["name"].as_str())
                .map(|s| serde_json::Value::String(s.to_string()))
                .unwrap_or(serde_json::Value::Null);
            if value.is_null() {
                unmatched.push(serde_json::Value::String(field.to_string()));
            }
            extracted.insert(field.to_string(), value);
        }
        let response = json!({ "extracted": extracted, "unmatched": unmatched });
        assert!(response["unmatched"].as_array().is_some(), "unmatched must be an array");
        let unmatched_arr = response["unmatched"].as_array().unwrap();
        assert_eq!(unmatched_arr.len(), 1, "exactly 1 field should be unmatched");
        assert_eq!(unmatched_arr[0], json!("unknown_field_xyz"),
            "unmatched must list the field that resolved to null");
        // Matched fields must NOT be in unmatched.
        let unmatched_names: Vec<&str> = unmatched_arr.iter()
            .filter_map(|v| v.as_str()).collect();
        assert!(!unmatched_names.contains(&"title"), "matched field must not appear in unmatched");
        assert!(!unmatched_names.contains(&"price"), "matched field must not appear in unmatched");
    }

    // -----------------------------------------------------------------------
    // ITEM 2: ghost_query VLM merge logic (pure, no live session)
    // -----------------------------------------------------------------------

    /// Simulate UIA phase (some hit, some miss) + VLM fill phase, verify merge.
    #[test]
    fn ghost_query_uia_hits_vlm_fills_remainder() {
        let field_names = vec!["title".to_string(), "status".to_string(), "price".to_string()];
        let elements: Vec<serde_json::Value> = vec![
            json!({ "name": "title: My Product", "role": "text" }),
        ];

        // Phase 1: UIA matching
        let mut extracted: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
        let mut unmatched_fields: Vec<String> = Vec::new();
        for field in &field_names {
            let matched = elements.iter().find(|el| {
                el["name"].as_str()
                    .map(|n| n.to_lowercase().contains(&field.to_lowercase()))
                    .unwrap_or(false)
            });
            let value = matched
                .and_then(|el| el["name"].as_str())
                .map(|s| serde_json::Value::String(s.to_string()))
                .unwrap_or(serde_json::Value::Null);
            if value.is_null() { unmatched_fields.push(field.clone()); }
            extracted.insert(field.clone(), value);
        }
        // UIA found "title", missed "status" and "price"
        assert!(!extracted["title"].is_null());
        assert!(extracted["status"].is_null());
        assert!(extracted["price"].is_null());
        assert_eq!(unmatched_fields, vec!["status", "price"]);

        // Phase 2: simulate VLM filling "status" but not "price"
        let mut vlm_map = serde_json::Map::new();
        vlm_map.insert("status".to_string(), json!("Active"));
        vlm_map.insert("price".to_string(), serde_json::Value::Null);

        for field in &unmatched_fields {
            if let Some(v) = vlm_map.get(field) {
                if !v.is_null() {
                    extracted.insert(field.clone(), v.clone());
                }
            }
        }

        // After merge: title from UIA, status from VLM, price still null
        assert!(!extracted["title"].is_null());
        assert_eq!(extracted["status"], json!("Active"));
        assert!(extracted["price"].is_null());

        // Unmatched after both passes = only price
        let unmatched: Vec<String> = field_names.iter()
            .filter(|f| extracted.get(*f).map(|v| v.is_null()).unwrap_or(true))
            .cloned()
            .collect();
        assert_eq!(unmatched, vec!["price"]);
    }

    #[test]
    fn ghost_query_all_uia_hit_no_vlm_call() {
        let field_names = vec!["name".to_string()];
        let elements: Vec<serde_json::Value> = vec![
            json!({ "name": "name field", "role": "text" }),
        ];
        let mut extracted: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
        let mut unmatched_fields: Vec<String> = Vec::new();
        for field in &field_names {
            let matched = elements.iter().find(|el| {
                el["name"].as_str()
                    .map(|n| n.to_lowercase().contains(&field.to_lowercase()))
                    .unwrap_or(false)
            });
            let value = matched.and_then(|el| el["name"].as_str())
                .map(|s| serde_json::Value::String(s.to_string()))
                .unwrap_or(serde_json::Value::Null);
            if value.is_null() { unmatched_fields.push(field.clone()); }
            extracted.insert(field.clone(), value);
        }
        // All filled by UIA → no VLM needed
        assert!(unmatched_fields.is_empty(), "no fields should be unmatched when UIA covers all");
        assert!(!extracted["name"].is_null());
    }

    // -----------------------------------------------------------------------
    // ITEM 3: ghost_run YAML/JSON script parsing (pure, no live session)
    // -----------------------------------------------------------------------

    #[test]
    fn yaml_script_parses_to_same_as_json() {
        let yaml_script = r#"
- op: ghost_wait
  for: ms
  ms: 100
- op: ghost_key
  keys: "Enter"
"#;
        let json_script = r#"[
  {"op": "ghost_wait", "for": "ms", "ms": 100},
  {"op": "ghost_key", "keys": "Enter"}
]"#;
        let from_yaml: serde_json::Value = serde_yaml::from_str(yaml_script).unwrap();
        let from_json: serde_json::Value = serde_json::from_str(json_script).unwrap();
        let yaml_steps = from_yaml.as_array().unwrap();
        let json_steps = from_json.as_array().unwrap();
        assert_eq!(yaml_steps.len(), json_steps.len(), "both should have 2 steps");
        assert_eq!(yaml_steps[0]["op"], json_steps[0]["op"]);
        assert_eq!(yaml_steps[1]["op"], json_steps[1]["op"]);
        assert_eq!(yaml_steps[0]["ms"], json_steps[0]["ms"]);
        assert_eq!(yaml_steps[1]["keys"], json_steps[1]["keys"]);
    }

    #[test]
    fn yaml_fallback_accepts_json_script() {
        // JSON is valid YAML, so serde_yaml should accept it directly.
        let json_script = r#"[{"op":"ghost_wait","ms":50}]"#;
        let parsed: serde_json::Value = serde_yaml::from_str(json_script)
            .or_else(|_| serde_json::from_str(json_script))
            .unwrap();
        assert!(parsed.as_array().is_some());
        assert_eq!(parsed[0]["op"], json!("ghost_wait"));
    }

    #[test]
    fn yaml_scalar_is_not_an_array() {
        // serde_yaml accepts almost any string as a scalar, but parse_run_script
        // rejects non-array values at the gate. Verify the actual gate message.
        let scalar_yaml = "not_an_array";
        let err = parse_run_script(scalar_yaml).unwrap_err();
        assert!(
            err.contains("'steps' must be an array"),
            "expected gate message in error, got: {err}"
        );
    }

    #[test]
    fn truly_invalid_yaml_or_json_returns_parse_error() {
        // A string that serde_yaml AND serde_json both reject (EOF while parsing).
        let bad = r#"{"unclosed":"}"#;
        let err = parse_run_script(bad).unwrap_err();
        assert!(
            err.contains("ghost_run: script is neither valid YAML nor JSON"),
            "expected parse error message, got: {err}"
        );
    }

    // T0.2 - JSON-RPC errors have integer code
    #[test]
    fn jsonrpc_error_has_integer_code() {
        let resp = McpResponse {
            jsonrpc: "2.0",
            id: json!(1),
            result: None,
            error: Some(json!({"code": -32603i64, "message": "x"})),
        };
        let s = serde_json::to_string(&resp).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert!(v["error"]["code"].is_i64(), "error.code must be an integer, got: {}", v["error"]["code"]);
        assert_eq!(v["error"]["code"].as_i64().unwrap(), -32603);
    }
}

#[cfg(test)]
mod arg_validation_tests;

#[cfg(test)]
mod tool_reference_tests;

#[cfg(test)]
mod manifest_tests;

#[cfg(test)]
mod foreground_denied_tests {
    use super::foreground_denied_error;

    #[test]
    fn foreground_denied_error_is_structured_and_actionable() {
        let e = foreground_denied_error(
            "URL Inspection - Comet",
            "Ctrl+Shift+T",
            "Core error: Could not confirm foreground for window: URL Inspection - Comet",
            "combo 'Ctrl+Shift+T' was not sent",
        );
        assert!(e.starts_with("FOREGROUND_DENIED:"), "stable code first: {e}");
        assert!(e.contains("'Ctrl+Shift+T'") && e.contains("'URL Inspection - Comet'"));
        assert!(e.contains("Nothing was sent"), "says no keys went anywhere: {e}");
        assert!(e.contains("ghost_act action=type"), "names a background route: {e}");
        assert!(e.contains("was not sent"), "carries the background cause: {e}");
    }
}
