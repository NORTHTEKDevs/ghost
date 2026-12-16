"""The control panel's HTTP surface: auth, events, input, stop, push-to-talk."""
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.request

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

from controller import Console, ScriptedBrain, Session  # noqa: E402
from ghost_mcp import GhostMCP  # noqa: E402
from panel import Panel  # noqa: E402

APPROVE = {"type": "tool_use", "id": "a1", "name": "ghost_act",
           "input": {"window": "Invoice Editor", "name": "Approve", "action": "click"}}
CHECK = [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Status", "text": "Approved"}}]


class FakeTranscriber:
    def transcribe(self, audio, content_type):
        assert audio == b"x" * 3000
        return "approve it"


@pytest.fixture
def rig(tmp_path):
    g = GhostMCP([sys.executable, os.path.join(HERE, "fake_ghost.py")],
                 env={**os.environ, "FAKE_GHOST_LOG": str(tmp_path / "c.jsonl")}).initialize()
    brain = ScriptedBrain([
        [{"type": "tool_use", "id": "s1", "name": "ghost_shell", "input": {"cmd": "echo hi"}}],
        [APPROVE],
        [{"type": "tool_use", "id": "f1", "name": "finish", "input": {"summary": "Approved", "checks": CHECK}}],
    ])
    s = Session(g, brain, Console(out=lambda _: None, read_stdin=False))
    p = Panel(s, transcriber=FakeTranscriber())
    base = p.url.split("/?")[0]
    yield s, p, base, brain
    p.close()
    g.close()


def post(base, path, token, body=b"{}", ctype="application/json", origin=None):
    req = urllib.request.Request(base + path, data=body, method="POST",
                                 headers={"Content-Type": ctype, "X-Ghost-Token": token,
                                          **({"Origin": origin} if origin else {})})
    with urllib.request.urlopen(req, timeout=5) as r:
        return r.status, json.loads(r.read())


def test_requests_without_the_token_are_refused(rig):
    _, p, base, _ = rig
    with pytest.raises(urllib.error.HTTPError) as e:
        urllib.request.urlopen(base + "/status", timeout=5)
    assert e.value.code == 403
    with pytest.raises(urllib.error.HTTPError) as e:
        post(base, "/stop", "wrong")
    assert e.value.code == 403


def test_a_page_on_another_origin_cannot_drive_the_desktop(rig):
    _, p, base, _ = rig
    with pytest.raises(urllib.error.HTTPError) as e:
        post(base, "/input", p.token, json.dumps({"text": "rm -rf"}).encode(), origin="https://evil.example")
    assert e.value.code == 403


def test_panel_serves_the_app_and_status(rig):
    _, p, base, _ = rig
    html = urllib.request.urlopen(p.url, timeout=5).read().decode()
    assert "<title>Ghost</title>" in html
    st = json.loads(urllib.request.urlopen(base + "/status?t=" + p.token, timeout=5).read())
    assert st["state"] == "idle" and st["voice"] is True


def test_a_task_runs_from_the_panel_with_approval_and_streams_events(rig):
    s, p, base, _ = rig
    events = []
    s.listeners.append(lambda k, row: events.append(k))
    post(base, "/input", p.token, json.dumps({"text": "approve INV-2041"}).encode())
    task = s.idle_lines.get(timeout=5)
    done = {}
    t = threading.Thread(target=lambda: done.setdefault("o", s.run_task(task)))
    t.start()
    for _ in range(100):  # wait for the shell approval prompt
        if s.state == "approval":
            break
        time.sleep(0.02)
    assert s.state == "approval"
    post(base, "/input", p.token, json.dumps({"text": "y"}).encode())
    t.join(timeout=10)
    assert done["o"].status == "verified"
    assert {"ask", "approval", "tool", "finish", "task_end"} <= set(events)


def test_stop_from_the_panel_declines_a_pending_approval(rig):
    s, p, base, _ = rig
    done = {}
    t = threading.Thread(target=lambda: done.setdefault("o", s.run_task("x")))
    t.start()
    for _ in range(100):
        if s.state == "approval":
            break
        time.sleep(0.02)
    post(base, "/stop", p.token)
    t.join(timeout=10)
    assert done["o"].status == "stopped"


def test_push_to_talk_pauses_actions_and_the_words_become_input(rig):
    s, p, base, _ = rig
    post(base, "/hold", p.token, json.dumps({"on": True}).encode())
    assert not s.unpaused.is_set()
    status, body = post(base, "/voice", p.token, b"x" * 3000, ctype="audio/webm")
    assert status == 200 and body["text"] == "approve it"
    assert s.idle_lines.get(timeout=5) == "approve it"
    assert s.unpaused.is_set()


def test_event_stream_replays_and_streams(rig):
    s, p, base, _ = rig
    s._log("note", x=1)
    r = urllib.request.urlopen(base + "/events?t=" + p.token, timeout=5)
    seen = []
    for raw in r:
        line = raw.decode().strip()
        if line.startswith("event:"):
            seen.append(line.split(":", 1)[1].strip())
        if "note" in seen:
            break
    assert seen[0] == "hello" and "note" in seen
