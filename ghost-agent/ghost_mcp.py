"""A small, correct MCP stdio client for ghost-mcp.

Speaks newline-delimited JSON-RPC 2.0: initialize, notifications/initialized,
tools/list and tools/call. A reader thread routes each response to the call
waiting on its id, so a ghost_stop can be written to the server while another
call is still in flight. ghost-mcp detects a stop on its stdin reader thread,
before dispatch, so the stop lands even while a long ghost_wait is running.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import threading
from concurrent.futures import Future
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

PROTOCOL_VERSION = "2025-06-18"


class GhostError(RuntimeError):
    """A JSON-RPC level failure (the server could not run the call at all)."""


@dataclass
class ToolResult:
    """What a tools/call returned, kept structured for the model."""

    name: str
    ok: bool
    text: str
    data: Any = None
    images: list[dict] = field(default_factory=list)  # [{media_type, data}]

    @property
    def verified(self) -> bool | None:
        if isinstance(self.data, dict) and "verified" in self.data:
            return bool(self.data["verified"])
        return None


def find_ghost_exe(explicit: str | None = None) -> str:
    """Locate ghost-mcp: --ghost, $GHOST_MCP, PATH, then this repo's target/."""
    candidates: list[str | None] = [explicit, os.environ.get("GHOST_MCP")]
    for name in ("ghost-mcp", "ghost-mcp.exe"):
        candidates.append(shutil.which(name))
    root = Path(__file__).resolve().parent.parent
    for profile in ("release", "debug"):
        for name in ("ghost-mcp.exe", "ghost-mcp"):
            candidates.append(str(root / "target" / profile / name))
    for c in candidates:
        if c and Path(c).is_file():
            return c
    raise FileNotFoundError(
        "ghost-mcp not found. Pass --ghost PATH, set GHOST_MCP, put it on PATH, "
        "or build it with: cargo build --release -p ghost-mcp"
    )


def _decode_content(name: str, result: dict) -> ToolResult:
    """Turn an MCP content[] envelope into text, parsed JSON and images."""
    texts: list[str] = []
    images: list[dict] = []
    for block in result.get("content", []) or []:
        if block.get("type") == "text":
            texts.append(block.get("text", ""))
        elif block.get("type") == "image":
            images.append({"media_type": block.get("mimeType", "image/png"), "data": block.get("data", "")})
    text = "\n".join(texts)
    data: Any = None
    try:
        data = json.loads(text) if text else None
    except ValueError:
        data = None
    # Ghost returns screenshots as base64 fields inside the JSON. Lift them into
    # real image blocks so the model sees pixels and the text stays small.
    if isinstance(data, dict):
        for key, media in (("jpeg_base64", "image/jpeg"), ("png_base64", "image/png")):
            if isinstance(data.get(key), str):
                images.append({"media_type": media, "data": data.pop(key)})
        if images:
            text = json.dumps(data, separators=(",", ":"))
    return ToolResult(name=name, ok=not result.get("isError", False), text=text, data=data, images=images)


class GhostMCP:
    def __init__(self, argv: list[str], env: dict | None = None):
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        self._id = 0
        self._id_lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._pending: dict[int, Future] = {}
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()
        self.server_info: dict = {}
        self.tools: list[dict] = []

    # -- transport ---------------------------------------------------------
    def _read_loop(self) -> None:
        assert self.proc.stdout is not None
        for raw in self.proc.stdout:
            try:
                msg = json.loads(raw)
            except ValueError:
                continue  # not a JSON-RPC line
            fut = self._pending.pop(msg.get("id"), None) if "id" in msg else None
            if fut is not None and not fut.done():
                fut.set_result(msg)
        err = GhostError("ghost-mcp exited")
        for fut in list(self._pending.values()):
            if not fut.done():
                fut.set_exception(err)
        self._pending.clear()

    def _write(self, obj: dict) -> None:
        assert self.proc.stdin is not None
        line = (json.dumps(obj) + "\n").encode()
        with self._write_lock:
            self.proc.stdin.write(line)
            self.proc.stdin.flush()

    def request_async(self, method: str, params: dict | None = None) -> Future:
        with self._id_lock:
            self._id += 1
            rid = self._id
        fut: Future = Future()
        self._pending[rid] = fut
        self._write({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}})
        return fut

    def request(self, method: str, params: dict | None = None, timeout: float | None = 660) -> dict:
        msg = self.request_async(method, params).result(timeout=timeout)
        if "error" in msg:
            e = msg["error"]
            raise GhostError(f"{method}: {e.get('message')} (code {e.get('code')})")
        return msg.get("result", {})

    def notify(self, method: str, params: dict | None = None) -> None:
        self._write({"jsonrpc": "2.0", "method": method, "params": params or {}})

    # -- MCP ---------------------------------------------------------------
    def initialize(self) -> GhostMCP:
        res = self.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "ghost-agent", "version": "2.0.0"},
            },
            timeout=30,
        )
        self.server_info = res.get("serverInfo", {})
        self.notify("notifications/initialized")
        self.tools = self.request("tools/list", timeout=30).get("tools", [])
        return self

    def call(self, name: str, arguments: dict | None = None, timeout: float | None = 660) -> ToolResult:
        res = self.request("tools/call", {"name": name, "arguments": arguments or {}}, timeout=timeout)
        return _decode_content(name, res)

    def stop(self) -> None:
        """Emergency stop for this server. Safe to call while a call is in flight."""
        try:
            self.request_async("tools/call", {"name": "ghost_stop", "arguments": {"scope": "process"}})
        except (OSError, ValueError):
            pass

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
