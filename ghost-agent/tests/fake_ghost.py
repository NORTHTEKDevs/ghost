"""A stand-in for ghost-mcp: newline JSON-RPC over stdio, one fake app.

The app is a window "Invoice Editor" with an edit field "Status". Like the real
server, a ghost_stop is handled on the stdin reader thread before dispatch, so
it is answered while a slow call is still running. Calls are logged to
$FAKE_GHOST_LOG so tests can see what the agent really sent.
"""
import json
import os
import queue
import sys
import threading
import time

LOG = os.environ.get("FAKE_GHOST_LOG")
state = {"Status": "Pending", "stopped": False}
out_lock = threading.Lock()


def log(entry):
    if LOG:
        with open(LOG, "a") as f:
            f.write(json.dumps(entry) + "\n")


def send(obj):
    with out_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()


def text(v, err=False):
    r = {"content": [{"type": "text", "text": json.dumps(v) if not isinstance(v, str) else v}]}
    if err:
        r["isError"] = True
    return r


ANN_RO = {"readOnlyHint": True, "destructiveHint": False, "openWorldHint": False}
ANN_ACT = {"readOnlyHint": False, "destructiveHint": True, "openWorldHint": False}
ANN_OPEN = {"readOnlyHint": False, "destructiveHint": True, "openWorldHint": True}
TOOLS = [
    ("ghost_see", ANN_RO), ("ghost_act", ANN_ACT), ("ghost_assert", ANN_RO), ("ghost_wait", ANN_ACT),
    ("ghost_screenshot", ANN_RO), ("ghost_window", ANN_ACT), ("ghost_session_state", ANN_RO),
    ("ghost_find", ANN_RO), ("ghost_shell", ANN_OPEN), ("ghost_stop", ANN_ACT), ("ghost_reset", ANN_ACT), ("ghost_stats", ANN_RO),
]


def call(name, a):
    log({"call": name, "args": a})
    acting = name in ("ghost_act", "ghost_shell", "ghost_window") and a.get("op") != "list"
    if state["stopped"] and acting:
        return text("stopped: automation is halted (ghost_stop)", err=True)
    if name == "ghost_reset":
        state["stopped"] = False
        return text({"ok": True})
    if name == "ghost_session_state":
        return text({"foreground_title": "Terminal", "focus_policy": "background"})
    if name == "ghost_window":
        return text({"windows": [{"name": "Invoice Editor", "surface": "hidden"}]})
    if name == "ghost_see":
        els = [{"name": "Status", "role": "edit", "value": state["Status"]}, {"name": "Approve", "role": "button"},
               {"name": "Invoice", "role": "edit", "value": state.get("Invoice", "")}]
        if a.get("mode") == "delta":
            snaps = state.setdefault("snaps", {})
            seq = len(snaps) + 1
            snaps[seq] = els
            old = snaps.get(a.get("since_seq"))
            if old is None:
                return text({"seq": seq, "baseline": True, "added": els, "removed": [], "updated": []})
            upd = [e for e in els if e not in old]
            return text({"seq": seq, "baseline": False, "added": [], "removed": [], "updated": upd})
        return text({"elements": els})
    if name == "ghost_act":
        if a.get("name") == "Approve" and a.get("action") == "click":
            state["Status"] = "Approved"
            return text({"verified": True, "focus_preserved": True})
        if a.get("action") == "type" and a.get("name") in ("Status", "Invoice"):
            state[a["name"]] = a.get("text_input", a.get("text", ""))
            return text({"verified": True, "focus_preserved": True})
        return text({"verified": False})
    if name == "ghost_assert":
        got = state.get(a.get("name", ""), "")
        if a.get("predicate") == "element-exists" and a.get("name") in ("Status", "Approve"):
            return text({"passed": True})
        if a.get("predicate") == "value-equals" and got == a.get("text"):
            return text({"passed": True, "value": got})
        return text(f"assertion failed: value is {got!r}", err=True)
    if name == "ghost_wait":
        end = time.time() + a.get("ms", 0) / 1000
        while time.time() < end:
            if state["stopped"]:
                return text("stopped during wait", err=True)
            time.sleep(0.02)
        return text({"ok": True})
    if name == "ghost_find":
        if a.get("name") in ("Status", "Approve"):
            return text({"ok": True, "name": a["name"], "rect": {"left": 100, "top": 200, "right": 180, "bottom": 230}})
        return text(f"no element named {a.get('name')!r}", err=True)
    if name == "ghost_screenshot":
        return text({"jpeg_base64": "AAAA", "size_bytes": 3, "window": "Invoice Editor"})
    if name == "ghost_shell":
        return text({"output": "hi", "exit_code": 0})
    return text(f"unknown tool {name}", err=True)


work = queue.Queue()


def worker():
    while True:
        msg = work.get()
        if msg is None:
            return
        p = msg.get("params", {})
        m = msg.get("method")
        if m == "initialize":
            res = {"protocolVersion": p.get("protocolVersion"), "capabilities": {"tools": {}},
                   "serverInfo": {"name": "fake-ghost", "version": "0.0.1"}}
        elif m == "tools/list":
            res = {"tools": [{"name": n, "description": f"fake {n}", "annotations": ann,
                              "inputSchema": {"type": "object", "properties": {}}} for n, ann in TOOLS]}
        elif m == "tools/call":
            res = call(p["name"], p.get("arguments", {}))
        else:
            send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": f"unknown method {m}"}})
            continue
        send({"jsonrpc": "2.0", "id": msg["id"], "result": res})


threading.Thread(target=worker, daemon=True).start()
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        log({"notify": msg.get("method")})
        continue
    p = msg.get("params", {})
    if msg.get("method") == "tools/call" and p.get("name") == "ghost_stop":
        state["stopped"] = True  # out of band, like ghost-mcp's reader thread
        log({"call": "ghost_stop", "args": p.get("arguments", {})})
        send({"jsonrpc": "2.0", "id": msg["id"], "result": text({"stopped": True})})
        continue
    work.put(msg)
work.put(None)
