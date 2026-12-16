"""The control panel: a small local web app that shows and steers a live session.

Served on 127.0.0.1 only, behind a random per-run token, from the Python
standard library (no framework, no CDN, works offline). Events stream over
Server-Sent Events; the panel posts instructions, approvals, stop, and
push-to-talk audio back. Everything a panel sends goes through the same queue
as the terminal, so typing, speaking and the CLI behave identically: idle ->
new task, running -> steer, waiting on a prompt -> the answer.
"""
from __future__ import annotations

import json
import queue
import secrets
import shutil
import subprocess
import threading
import webbrowser
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

HTML = Path(__file__).with_name("panel.html")


class Panel:
    def __init__(self, session, host: str = "127.0.0.1", port: int = 0, transcriber=None, persist=None):
        self.session = session
        self.persist = persist  # called with the new settings so they survive a restart
        self.transcriber = transcriber
        self.token = secrets.token_urlsafe(18)
        self.recent: deque = deque(maxlen=600)
        self.subs: list[queue.Queue] = []
        self.lock = threading.Lock()
        session.listeners.append(self._broadcast)
        panel = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):  # quiet
                pass

            def _authorized(self) -> bool:
                q = parse_qs(urlparse(self.path).query)
                tok = (q.get("t") or [""])[0] or self.headers.get("X-Ghost-Token", "")
                if not secrets.compare_digest(tok, panel.token):
                    return False
                # A page on another origin must never drive the desktop.
                origin = self.headers.get("Origin")
                return origin is None or origin == f"http://{self.headers.get('Host')}"

            def _json(self, code: int, obj) -> None:
                body = json.dumps(obj).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                if not self._authorized():
                    return self._json(403, {"error": "bad token"})
                path = urlparse(self.path).path
                if path == "/":
                    body = HTML.read_bytes()
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("Content-Security-Policy",
                                     "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; "
                                     "media-src 'self' blob:; connect-src 'self'")
                    self.end_headers()
                    self.wfile.write(body)
                elif path == "/status":
                    self._json(200, panel.status())
                elif path == "/events":
                    self._sse()
                else:
                    self._json(404, {"error": "not found"})

            def _sse(self):
                q: queue.Queue = queue.Queue()
                with panel.lock:
                    backlog = list(panel.recent)
                    panel.subs.append(q)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                try:
                    self._send_event("hello", panel.status())
                    for row in backlog:
                        self._send_event(row["kind"], row)
                    while True:
                        try:
                            row = q.get(timeout=15)
                            self._send_event(row["kind"], row)
                        except queue.Empty:
                            self.wfile.write(b": keepalive\n\n")
                            self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass
                finally:
                    with panel.lock:
                        if q in panel.subs:
                            panel.subs.remove(q)

            def _send_event(self, kind, row):
                self.wfile.write(f"event: {kind}\ndata: {json.dumps(row)}\n\n".encode())
                self.wfile.flush()

            def do_POST(self):
                if not self._authorized():
                    return self._json(403, {"error": "bad token"})
                path = urlparse(self.path).path
                n = int(self.headers.get("Content-Length") or 0)
                if n > 25_000_000:
                    return self._json(413, {"error": "too large"})
                body = self.rfile.read(n) if n else b""
                if path == "/input":
                    text = (json.loads(body or b"{}").get("text") or "").strip()
                    if text:
                        panel.session.console.lines.put(text)
                    return self._json(200, {"ok": True})
                if path == "/settings":
                    try:
                        req = json.loads(body or b"{}")
                        new = panel.session.configure(**{k: req[k] for k in ("mode", "speed", "instructions") if k in req})
                    except (ValueError, TypeError) as e:
                        return self._json(400, {"error": str(e)})
                    if panel.persist:
                        try:
                            panel.persist(new)
                        except OSError:
                            pass
                    return self._json(200, {**new, "applies": "next task" if panel.session.running.is_set() else "now"})
                if path == "/stop":
                    panel.session.interrupt(hard=True)
                    return self._json(200, {"ok": True})
                if path == "/hold":  # mic pressed: pause actions while the human talks
                    on = json.loads(body or b"{}").get("on", True)
                    (panel.session.pause if on else panel.session.resume)()
                    return self._json(200, {"ok": True})
                if path == "/voice":
                    if panel.transcriber is None:
                        panel.session.resume()
                        return self._json(501, {"error": "voice needs: pip install faster-whisper"})
                    try:
                        text = panel.transcriber.transcribe(body, self.headers.get("Content-Type", "audio/webm"))
                    except Exception as e:
                        panel.session.resume()
                        return self._json(500, {"error": str(e)})
                    if text:
                        panel.session.console.lines.put(text)
                        panel.session._log("heard", text=text)
                    panel.session.resume()
                    return self._json(200, {"text": text})
                return self._json(404, {"error": "not found"})

        self.httpd = ThreadingHTTPServer((host, port), Handler)
        self.httpd.daemon_threads = True
        self.url = f"http://{host}:{self.httpd.server_address[1]}/?t={self.token}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def status(self) -> dict:
        s = self.session
        return {"state": s.state, "voice": self.transcriber is not None, "approve": s.policy.mode,
                "tools": len(s.tools), "models": getattr(s, "models", ""),
                "server": getattr(s.ghost, "server_info", {}).get("version", ""), **s.settings(),
                "overlay": s.overlay is not None, "global_stop": bool(getattr(s, "global_stop", False)),
                "routed": hasattr(s.brain, "careful")}

    def _broadcast(self, kind: str, row: dict) -> None:
        row = {**row, "kind": kind}
        with self.lock:
            if kind != "text":  # streamed text is replayed as one block via model events
                self.recent.append(row)
            subs = list(self.subs)
        for q in subs:
            q.put(row)

    def open(self) -> None:
        """Open as a small app window (Edge/Chrome --app) if possible, else a browser tab."""
        import os

        candidates = [shutil.which(e) for e in ("msedge", "chrome", "google-chrome", "chromium", "brave")]
        for base in (os.environ.get("ProgramFiles(x86)"), os.environ.get("ProgramFiles"), os.environ.get("LOCALAPPDATA")):
            if base:
                candidates += [os.path.join(base, "Microsoft", "Edge", "Application", "msedge.exe"),
                               os.path.join(base, "Google", "Chrome", "Application", "chrome.exe")]
        for path in candidates:
            if path and os.path.isfile(path):
                try:
                    subprocess.Popen([path, f"--app={self.url}", "--window-size=460,760"],
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    return
                except OSError:
                    continue
        webbrowser.open(self.url)

    def close(self) -> None:
        self.httpd.shutdown()
