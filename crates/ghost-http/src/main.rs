//! `ghost-http`: REST server exposing Ghost automation over HTTP.
//!
//! Any language (Python, JS, curl) can drive Windows automation:
//!
//!   curl -X POST http://127.0.0.1:7878/click -d '{"name":"Submit"}' -H "content-type: application/json"
//!   curl http://127.0.0.1:7878/list-windows
//!   curl -X POST http://127.0.0.1:7878/run -d @intent.json -H "content-type: application/json"
//!
//! GhostSession holds !Send COM handles, so it runs on a dedicated OS thread
//! and we dispatch requests to it via a channel actor.

use axum::{extract::State, http::StatusCode, response::{IntoResponse, Json}, routing::{get, post}, Router};
use clap::Parser;
use ghost_session::{By, GhostSession, Region};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

/// The platform engine: `ghost-core` on Windows, `ghost-linux` on Linux.
/// Both expose the same module tree, so call sites are identical.
mod engine {
    #[cfg(windows)]
    pub use ghost_core::*;
    #[cfg(target_os = "linux")]
    pub use ghost_linux::*;
    // Nothing here calls into the macOS engine: `system::dpi` is Windows and Linux only.
    #[cfg(target_os = "macos")]
    #[allow(unused_imports)]
    pub use ghost_macos::*;
}


#[derive(Parser)]
#[command(name = "ghost-http", version, about = "HTTP REST server for Ghost desktop automation")]
struct Cli {
    /// Address to bind to.
    #[arg(long, default_value = "127.0.0.1:7878")]
    addr: String,

    /// Per-action timeout in milliseconds.
    #[arg(long, default_value_t = 5000)]
    timeout_ms: u64,
}

/// Commands sent from HTTP handlers to the session thread.
enum Cmd {
    Click { by: By, reply: oneshot::Sender<Result<Value, String>> },
    ClickAt { x: i32, y: i32, reply: oneshot::Sender<Result<Value, String>> },
    Type { by: By, text: String, reply: oneshot::Sender<Result<Value, String>> },
    Press { key: String, reply: oneshot::Sender<Result<Value, String>> },
    Hotkey { mods: Vec<String>, key: String, reply: oneshot::Sender<Result<Value, String>> },
    Screenshot { reply: oneshot::Sender<Result<Vec<u8>, String>> },
    Launch { exe: String, reply: oneshot::Sender<Result<Value, String>> },
    ListWindows { reply: oneshot::Sender<Result<Value, String>> },
    FocusWindow { name: String, reply: oneshot::Sender<Result<Value, String>> },
    WindowState { name: String, state: String, reply: oneshot::Sender<Result<Value, String>> },
    Describe { window: Option<String>, reply: oneshot::Sender<Result<Value, String>> },
    DescribeDelta { window: Option<String>, since_seq: Option<u64>, reply: oneshot::Sender<Result<Value, String>> },
    GetClipboard { reply: oneshot::Sender<Result<Value, String>> },
    SetClipboard { text: String, reply: oneshot::Sender<Result<Value, String>> },
    Run { json: String, reply: oneshot::Sender<Result<Value, String>> },
}

#[derive(Clone)]
struct AppState {
    tx: mpsc::UnboundedSender<Cmd>,
}

fn spawn_session_thread(timeout_ms: u64) -> mpsc::UnboundedSender<Cmd> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            let session = match GhostSession::new() {
                Ok(s) => s.with_timeout(timeout_ms),
                Err(e) => {
                    eprintln!("ghost-http: session init failed: {e}");
                    return;
                }
            };
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    Cmd::Click { by, reply } => {
                        let r = async {
                            let el = session.find(by).await.map_err(|e| e.to_string())?;
                            el.click().map_err(|e| e.to_string())?;
                            Ok(json!({"ok": true}))
                        }.await;
                        let _ = reply.send(r);
                    }
                    Cmd::ClickAt { x, y, reply } => {
                        let r = session.click_at(x, y).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Type { by, text, reply } => {
                        let r = async {
                            let el = session.find(by).await.map_err(|e| e.to_string())?;
                            el.type_text(&text).map_err(|e| e.to_string())?;
                            Ok(json!({"ok": true}))
                        }.await;
                        let _ = reply.send(r);
                    }
                    Cmd::Press { key, reply } => {
                        let r = session.press(&key).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Hotkey { mods, key, reply } => {
                        let mods_ref: Vec<&str> = mods.iter().map(|s| s.as_str()).collect();
                        let r = session.hotkey(&mods_ref, &key).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Screenshot { reply } => {
                        let r = session.screenshot(Region::full()).await.map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Launch { exe, reply } => {
                        let r = session.launch(&exe).await.map(|pid| json!({"pid": pid})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::ListWindows { reply } => {
                        let r = session.list_windows().await.map(|ws| {
                            let list: Vec<Value> = ws.iter().map(|w| json!({
                                "name": w.name, "pid": w.pid, "focused": w.focused
                            })).collect();
                            json!({"windows": list})
                        }).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::FocusWindow { name, reply } => {
                        let r = session.focus_window(&name).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::WindowState { name, state, reply } => {
                        let r = session.window_state(&name, &state).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Describe { window, reply } => {
                        let r = session.describe_screen(window.as_deref()).await.map(|els| {
                            let list: Vec<Value> = els.iter().map(|e| json!({
                                "name": e.name, "role": e.role,
                                "left": e.left, "top": e.top, "right": e.right, "bottom": e.bottom
                            })).collect();
                            json!({"elements": list})
                        }).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::DescribeDelta { window, since_seq, reply } => {
                        let r = session.describe_screen_delta(window.as_deref(), since_seq).await
                            .map(|d| serde_json::to_value(d).unwrap_or_default())
                            .map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::GetClipboard { reply } => {
                        let r = session.get_clipboard().await.map(|t| json!({"text": t})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::SetClipboard { text, reply } => {
                        let r = session.set_clipboard(&text).await.map(|_| json!({"ok": true})).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    Cmd::Run { json: intent, reply } => {
                        let r = session.execute_intent(&intent).await
                            .map(|res| serde_json::to_value(res).unwrap_or_default())
                            .map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                }
            }
        });
    });
    tx
}

async fn send<T>(tx: &mpsc::UnboundedSender<Cmd>, build: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Cmd) -> Result<T, (StatusCode, String)> {
    let (rtx, rrx) = oneshot::channel();
    tx.send(build(rtx)).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "session thread gone".into()))?;
    rrx.await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "session dropped reply".into()))?
        .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))
}

fn json_err(e: (StatusCode, String)) -> (StatusCode, Json<Value>) {
    (e.0, Json(json!({"error": e.1})))
}

/// Every route that changes something calls this before queueing its command:
/// while the emergency stop is active (Ctrl+Alt+G, or `ghost_stop` in any
/// Ghost process) it answers 409 instead. The session paths check again when
/// the command runs, in case the stop arrived while it waited in the queue.
fn refuse_if_stopped() -> Result<(), (StatusCode, Json<Value>)> {
    refuse_if(ghost_session::error::is_stopped())
}

/// The refusal itself, given whether the stop is active. Split out so a test
/// can check it without raising the process-wide stop flag, which made every
/// route test running beside it answer 409.
fn refuse_if(stopped: bool) -> Result<(), (StatusCode, Json<Value>)> {
    if stopped {
        Err(json_err((StatusCode::CONFLICT, ghost_session::error::stop_refusal())))
    } else {
        Ok(())
    }
}

#[derive(Deserialize)]
struct ByReq { name: Option<String>, role: Option<String> }
impl ByReq {
    fn into_by(self) -> Result<By, (StatusCode, String)> {
        match (self.name, self.role) {
            (Some(n), _) => Ok(By::name(&n)),
            (_, Some(r)) => Ok(By::role(&r)),
            _ => Err((StatusCode::BAD_REQUEST, "must include name or role".into())),
        }
    }
}

#[derive(Deserialize)] struct ClickAt { x: i32, y: i32 }
#[derive(Deserialize)] struct TypeReq { name: Option<String>, role: Option<String>, text: String }
#[derive(Deserialize)] struct PressReq { key: String }
#[derive(Deserialize)] struct HotkeyReq { mods: Vec<String>, key: String }
#[derive(Deserialize)] struct LaunchReq { exe: String }
#[derive(Deserialize)] struct FocusReq { name: String }
#[derive(Deserialize)] struct WindowStateReq { name: String, state: String }
#[derive(Deserialize)] struct DescribeReq { window: Option<String>, since_seq: Option<u64> }
#[derive(Deserialize)] struct ClipReq { text: String }

async fn h_click(State(s): State<AppState>, Json(req): Json<ByReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    let by = req.into_by().map_err(json_err)?;
    send(&s.tx, |reply| Cmd::Click { by, reply }).await.map(Json).map_err(json_err)
}
async fn h_click_at(State(s): State<AppState>, Json(r): Json<ClickAt>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::ClickAt { x: r.x, y: r.y, reply }).await.map(Json).map_err(json_err)
}
async fn h_type(State(s): State<AppState>, Json(r): Json<TypeReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    let by = ByReq { name: r.name, role: r.role }.into_by().map_err(json_err)?;
    send(&s.tx, |reply| Cmd::Type { by, text: r.text, reply }).await.map(Json).map_err(json_err)
}
async fn h_press(State(s): State<AppState>, Json(r): Json<PressReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::Press { key: r.key, reply }).await.map(Json).map_err(json_err)
}
async fn h_hotkey(State(s): State<AppState>, Json(r): Json<HotkeyReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::Hotkey { mods: r.mods, key: r.key, reply }).await.map(Json).map_err(json_err)
}
async fn h_screenshot(State(s): State<AppState>) -> Result<([(axum::http::HeaderName, &'static str); 1], Vec<u8>), (StatusCode, Json<Value>)> {
    let png = send(&s.tx, |reply| Cmd::Screenshot { reply }).await.map_err(json_err)?;
    Ok(([(axum::http::header::CONTENT_TYPE, "image/png")], png))
}
async fn h_launch(State(s): State<AppState>, Json(r): Json<LaunchReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::Launch { exe: r.exe, reply }).await.map(Json).map_err(json_err)
}
async fn h_list_windows(State(s): State<AppState>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    send(&s.tx, |reply| Cmd::ListWindows { reply }).await.map(Json).map_err(json_err)
}
async fn h_focus_window(State(s): State<AppState>, Json(r): Json<FocusReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::FocusWindow { name: r.name, reply }).await.map(Json).map_err(json_err)
}
async fn h_window_state(State(s): State<AppState>, Json(r): Json<WindowStateReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::WindowState { name: r.name, state: r.state, reply }).await.map(Json).map_err(json_err)
}
async fn h_describe(State(s): State<AppState>, Json(r): Json<DescribeReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if r.since_seq.is_some() {
        send(&s.tx, |reply| Cmd::DescribeDelta { window: r.window, since_seq: r.since_seq, reply }).await.map(Json).map_err(json_err)
    } else {
        send(&s.tx, |reply| Cmd::Describe { window: r.window, reply }).await.map(Json).map_err(json_err)
    }
}
async fn h_get_clip(State(s): State<AppState>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    send(&s.tx, |reply| Cmd::GetClipboard { reply }).await.map(Json).map_err(json_err)
}
async fn h_set_clip(State(s): State<AppState>, Json(r): Json<ClipReq>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::SetClipboard { text: r.text, reply }).await.map(Json).map_err(json_err)
}
async fn h_run(State(s): State<AppState>, Json(body): Json<Value>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    refuse_if_stopped()?;
    send(&s.tx, |reply| Cmd::Run { json: body.to_string(), reply }).await.map(Json).map_err(json_err)
}

async fn h_health() -> Json<Value> {
    Json(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "service": "ghost-http"}))
}

async fn h_tools() -> Json<Value> {
    Json(json!({
        "endpoints": [
            {"path": "/health", "method": "GET"},
            {"path": "/click", "method": "POST", "body": {"name": "string?", "role": "string?"}},
            {"path": "/click-at", "method": "POST", "body": {"x": "int", "y": "int"}},
            {"path": "/type", "method": "POST", "body": {"name": "string?", "role": "string?", "text": "string"}},
            {"path": "/press", "method": "POST", "body": {"key": "string"}},
            {"path": "/hotkey", "method": "POST", "body": {"mods": ["string"], "key": "string"}},
            {"path": "/screenshot", "method": "GET", "response": "image/png"},
            {"path": "/launch", "method": "POST", "body": {"exe": "string"}},
            {"path": "/list-windows", "method": "GET"},
            {"path": "/focus-window", "method": "POST", "body": {"name": "string"}},
            {"path": "/window-state", "method": "POST", "body": {"name": "string", "state": "maximize|minimize|restore|close"}},
            {"path": "/describe", "method": "POST", "body": {"window": "string?", "since_seq": "int?"}},
            {"path": "/clipboard", "method": "GET"},
            {"path": "/clipboard", "method": "POST", "body": {"text": "string"}},
            {"path": "/run", "method": "POST", "body": "intent JSON (steps, abort_if, retry_if, max_duration_ms)"}
        ]
    }))
}

#[tokio::main]
async fn main() {
    // Physical-pixel coordinates. Must precede any window/DC use. Gated: the
    // macOS engine has no dpi module (there is no Win32-style DPI-awareness
    // declaration on macOS -- the windowing model handles this itself), so
    // this path doesn't exist there (see docs/macos-build.md).
    #[cfg(any(windows, target_os = "linux"))]
    engine::system::dpi::ensure_process_dpi_aware();
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    let cli = Cli::parse();

    let addr = match loopback_addr(&cli.addr) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ghost-http: {e}");
            std::process::exit(2);
        }
    };

    let tx = spawn_session_thread(cli.timeout_ms);
    let listener = tokio::net::TcpListener::bind(addr).await
        .expect("bind failed");
    let bound = listener.local_addr().expect("local addr");
    let app = build_router(tx, bound);
    eprintln!("ghost-http listening on http://{}", addr);
    eprintln!("  curl http://{}/tools  for endpoint docs", addr);
    axum::serve(listener, app).await.expect("serve failed");
}

/// `--addr` must be a loopback address. The Host check refuses every remote
/// request anyway, so a non-loopback bind could only ever be a misconfiguration.
fn loopback_addr(raw: &str) -> Result<std::net::SocketAddr, String> {
    let fixed = match raw.strip_prefix("localhost:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => raw.to_string(),
    };
    let addr: std::net::SocketAddr = fixed.parse().map_err(|_| {
        format!("--addr '{raw}' is not a loopback IP:port (use 127.0.0.1:PORT, [::1]:PORT or localhost:PORT)")
    })?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "--addr '{raw}' is not a loopback address. ghost-http has no authentication and only serves local clients; bind 127.0.0.1, [::1] or localhost"
        ));
    }
    if addr.port() == 0 {
        return Err(format!("--addr '{raw}': port 0 is not allowed, pick a fixed loopback port"));
    }
    Ok(addr)
}

/// The Host values a local client may send to a server bound at `bound`:
/// 127.0.0.1, localhost, [::1] and the bound address itself, each with the
/// bound port, and without a port only when that port is 80 (the default a
/// client omits).
fn accepted_hosts(bound: std::net::SocketAddr) -> Vec<String> {
    let port = bound.port();
    let ip = match bound.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let mut names = vec!["127.0.0.1".to_string(), "localhost".to_string(), "[::1]".to_string()];
    if !names.contains(&ip) {
        names.push(ip);
    }
    let mut hosts: Vec<String> = names.iter().map(|n| format!("{n}:{port}")).collect();
    if port == 80 {
        hosts.extend(names);
    }
    hosts
}

/// Accept only requests a local script sends: Host is this server's own
/// loopback name and port (DNS rebinding sends the attacker's name), and no
/// Origin header (browsers attach one to every cross-origin POST, including
/// `text/plain` "simple" requests that skip the CORS preflight).
async fn guard_request(
    State(hosts): State<std::sync::Arc<Vec<String>>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let host_ok = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| hosts.contains(&h.to_ascii_lowercase()));
    if !host_ok {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden: Host must be 127.0.0.1, localhost, [::1] or the bound address, with this server's port"}))).into_response();
    }
    if req.headers().contains_key(axum::http::header::ORIGIN) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden: browser requests (Origin header) are not accepted"}))).into_response();
    }
    next.run(req).await
}

fn build_router(tx: mpsc::UnboundedSender<Cmd>, bound: std::net::SocketAddr) -> Router {
    let hosts = std::sync::Arc::new(accepted_hosts(bound));
    let state = AppState { tx };
    Router::new()
        .route("/health", get(h_health))
        .route("/", get(h_tools))
        .route("/tools", get(h_tools))
        .route("/click", post(h_click))
        .route("/click-at", post(h_click_at))
        .route("/type", post(h_type))
        .route("/press", post(h_press))
        .route("/hotkey", post(h_hotkey))
        .route("/screenshot", get(h_screenshot))
        .route("/launch", post(h_launch))
        .route("/list-windows", get(h_list_windows))
        .route("/focus-window", post(h_focus_window))
        .route("/window-state", post(h_window_state))
        .route("/describe", post(h_describe))
        .route("/clipboard", get(h_get_clip).post(h_set_clip))
        .route("/run", post(h_run))
        .with_state(state)
        // Removing CORS headers alone is not enough: a cross-origin POST with a
        // simple content type is sent (and acted on) without a preflight, and
        // DNS rebinding makes the page same-origin. So every route checks Host
        // and Origin, and /run only takes JSON.
        .layer(axum::middleware::from_fn_with_state(hosts, guard_request))
}

#[cfg(all(test, windows))]
mod tests {
    use super::{refuse_if, refuse_if_stopped};
    use axum::http::StatusCode;

    /// The refusal is checked through `refuse_if` rather than by raising the
    /// process-wide stop flag: the tests in this binary run in parallel, and
    /// a raised flag made the route tests beside this one answer 409.
    #[test]
    fn action_routes_answer_409_while_stopped() {
        let (code, body) = refuse_if(true).expect_err("must refuse while stopped");
        assert_eq!(code, StatusCode::CONFLICT);
        let error = body.0["error"].as_str().unwrap();
        assert!(error.contains("stopped") && !error.contains("ghost_reset"), "{error}");
        assert!(refuse_if(false).is_ok());
        assert!(refuse_if_stopped().is_ok(), "no stop is raised in this test process");
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    /// A session stand-in: answers ListWindows, refuses everything else, never
    /// touches the desktop.
    fn fake_router(port: u16) -> Router {
        fake_router_at(&format!("127.0.0.1:{port}"))
    }

    fn fake_router_at(bound: &str) -> Router {
        let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    Cmd::ListWindows { reply } => { let _ = reply.send(Ok(json!({"windows": []}))); }
                    Cmd::Run { reply, .. } => { let _ = reply.send(Ok(json!({"ran": true}))); }
                    _ => {}
                }
            }
        });
        build_router(tx, bound.parse().unwrap())
    }

    async fn status(app: Router, req: Request<Body>) -> StatusCode {
        app.oneshot(req).await.unwrap().status()
    }

    fn get_req(host: Option<&str>, origin: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().uri("/list-windows");
        if let Some(h) = host { b = b.header(header::HOST, h); }
        if let Some(o) = origin { b = b.header(header::ORIGIN, o); }
        b.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn good_host_passes() {
        for h in ["127.0.0.1:7878", "localhost:7878", "[::1]:7878", "LocalHost:7878"] {
            assert_eq!(status(fake_router(7878), get_req(Some(h), None)).await, StatusCode::OK, "{h}");
        }
    }

    #[tokio::test]
    async fn bad_or_missing_host_is_403() {
        for h in [Some("evil.example:7878"), Some("127.0.0.1:9999"), Some("127.0.0.1"), Some("localhost.evil.com:7878"), None] {
            assert_eq!(status(fake_router(7878), get_req(h, None)).await, StatusCode::FORBIDDEN, "{h:?}");
        }
    }

    #[tokio::test]
    async fn the_bound_loopback_address_is_an_accepted_host() {
        for h in ["127.0.0.2:7878", "127.0.0.1:7878", "localhost:7878"] {
            assert_eq!(status(fake_router_at("127.0.0.2:7878"), get_req(Some(h), None)).await, StatusCode::OK, "{h}");
        }
        assert_eq!(status(fake_router_at("[::1]:7878"), get_req(Some("[::1]:7878"), None)).await, StatusCode::OK);
        for h in ["127.0.0.3:7878", "127.0.0.2:7879", "127.0.0.2"] {
            assert_eq!(status(fake_router_at("127.0.0.2:7878"), get_req(Some(h), None)).await, StatusCode::FORBIDDEN, "{h}");
        }
        assert_eq!(status(fake_router(7878), get_req(Some("127.0.0.2:7878"), None)).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_port_less_host_is_accepted_only_on_port_80() {
        for h in ["127.0.0.1", "localhost", "[::1]", "127.0.0.1:80"] {
            assert_eq!(status(fake_router(80), get_req(Some(h), None)).await, StatusCode::OK, "{h}");
        }
        assert_eq!(status(fake_router_at("127.0.0.2:80"), get_req(Some("127.0.0.2"), None)).await, StatusCode::OK);
        for h in ["127.0.0.1", "localhost", "[::1]"] {
            assert_eq!(status(fake_router(7878), get_req(Some(h), None)).await, StatusCode::FORBIDDEN, "{h}");
        }
    }

    #[tokio::test]
    async fn any_origin_is_403() {
        for o in ["http://evil.example", "http://127.0.0.1:7878", "null"] {
            assert_eq!(status(fake_router(7878), get_req(Some("127.0.0.1:7878"), Some(o))).await, StatusCode::FORBIDDEN, "{o}");
        }
    }

    #[tokio::test]
    async fn run_requires_json_content_type() {
        let req = |ct: Option<&str>| {
            let mut b = Request::builder().method("POST").uri("/run").header(header::HOST, "127.0.0.1:7878");
            if let Some(c) = ct { b = b.header(header::CONTENT_TYPE, c); }
            b.body(Body::from(r#"{"steps":[]}"#)).unwrap()
        };
        assert_eq!(status(fake_router(7878), req(Some("text/plain"))).await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(status(fake_router(7878), req(None)).await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(status(fake_router(7878), req(Some("application/json"))).await, StatusCode::OK);
    }

    async fn call(method: &str, uri: &str, body: Option<&str>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "127.0.0.1:7878");
        if body.is_some() { b = b.header(header::CONTENT_TYPE, "application/json"); }
        let req = b.body(body.map_or_else(Body::empty, |t| Body::from(t.to_owned()))).unwrap();
        let resp = fake_router(7878).oneshot(req).await.unwrap();
        let code = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// `/tools` is how a client discovers the API, so every endpoint it lists
    /// must be routed with that method. An empty JSON body is enough to tell
    /// "routed" (400/422/500 from the fake session) from 404/405. GET
    /// /clipboard is left out: it would ask the session for the clipboard,
    /// and its POST twin already proves the path is routed.
    #[tokio::test]
    async fn every_endpoint_tools_lists_is_routed() {
        let (code, tools) = call("GET", "/tools", None).await;
        assert_eq!(code, StatusCode::OK);
        let endpoints = tools["endpoints"].as_array().expect("endpoints array");
        assert!(endpoints.len() >= 15, "{tools}");
        for e in endpoints {
            let (path, method) = (e["path"].as_str().unwrap(), e["method"].as_str().unwrap());
            if path == "/clipboard" && method == "GET" { continue; }
            let body = (method == "POST").then_some("{}");
            let (code, _) = call(method, path, body).await;
            assert!(code != StatusCode::NOT_FOUND && code != StatusCode::METHOD_NOT_ALLOWED, "{method} {path} -> {code}");
        }
    }

    #[tokio::test]
    async fn click_without_name_or_role_is_400() {
        let (code, body) = call("POST", "/click", Some("{}")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "must include name or role");
    }

    #[tokio::test]
    async fn health_reports_the_crate_version() {
        let (code, body) = call("GET", "/health", None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn addr_must_be_loopback() {
        for ok in ["127.0.0.1:7878", "[::1]:7878", "localhost:7878", "127.0.0.2:80"] {
            assert!(loopback_addr(ok).is_ok(), "{ok}");
        }
        for bad in ["0.0.0.0:7878", "192.168.1.5:7878", "[::]:7878", "example.com:80", "7878", "127.0.0.1:0", ""] {
            let e = loopback_addr(bad).expect_err(bad);
            assert!(e.contains("loopback"), "{bad}: {e}");
        }
    }
}
