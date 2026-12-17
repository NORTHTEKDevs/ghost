"""Guide mode, on-screen pointing, speed, custom instructions, settings and the global stop."""
import json
import os
import sys
import urllib.request

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
sys.path.insert(0, HERE)

from controller import RoutedBrain, ScriptedBrain  # noqa: E402
from hotkey import DoubleTap  # noqa: E402
from test_agent import GOOD_CHECK, Tagged, calls, ghost, make, use  # noqa: E402,F401

import settings  # noqa: E402


class FakeOverlay:
    def __init__(self):
        self.shown, self.cleared = [], 0

    def show(self, rect, label):
        self.shown.append((rect, label))
        return True

    def clear(self):
        self.cleared += 1


def test_point_at_finds_the_control_and_draws_a_ring(ghost):
    ov = FakeOverlay()
    events = []
    s, _, _, _ = make(ghost, [
        [use(1, "point_at", {"window": "Invoice Editor", "name": "Approve", "label": "Click Approve"})],
        [use(2, "give_up", {"reason": "demo"})],
    ], overlay=ov)
    s.listeners.append(lambda k, row: events.append(row) if k == "point" else None)
    s.run_task("where is approve?")
    assert ov.shown == [([100, 200, 180, 230], "Click Approve")]
    assert ov.cleared == 1  # the ring never outlives the task
    assert events[0]["drawn"] is True and events[0]["rect"] == [100, 200, 180, 230]
    assert {"call": "ghost_find", "args": {"window": "Invoice Editor", "name": "Approve"}} in calls(ghost)


def test_point_at_a_missing_control_tells_the_model(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "point_at", {"name": "Nope", "label": "x"})],
        [use(2, "give_up", {"reason": "demo"})],
    ], overlay=FakeOverlay())
    s.run_task("x")
    result = brain.seen[1][-1]["content"][0]
    assert result["is_error"] and "could not find" in result["content"][0]["text"]


def test_guide_mode_hides_and_refuses_every_action(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "ghost_act", {"window": "Invoice Editor", "name": "Approve", "action": "click"})],
        [use(2, "give_up", {"reason": "guide"})],
    ], mode="guide")
    s.run_task("show me how to approve")
    names = {t["name"] for t in s.tools}
    assert "ghost_act" not in names and "ghost_shell" not in names
    assert {"point_at", "ghost_see", "ghost_wait", "ghost_assert", "finish"} <= names
    assert any("GUIDE MODE" in b["text"] for b in s.system)
    assert not any(c.get("call") == "ghost_act" for c in calls(ghost))  # nothing reached Ghost
    refused = brain.seen[1][-1]["content"][0]
    assert refused["is_error"] and "guide mode" in refused["content"][0]["text"]


def test_settings_apply_at_the_next_task_not_mid_task(ghost):
    s, _, _, _ = make(ghost, [[use(1, "give_up", {"reason": "a"})], [use(2, "give_up", {"reason": "b"})]])
    s.run_task("one")
    assert "ghost_act" in {t["name"] for t in s.tools}
    s.configure(mode="guide")
    assert "ghost_act" in {t["name"] for t in s.tools}  # unchanged until a task starts
    s.run_task("two")
    assert "ghost_act" not in {t["name"] for t in s.tools}
    with pytest.raises(ValueError):
        s.configure(speed="ludicrous")


def test_custom_instructions_reach_the_cached_system_prompt(ghost):
    s, _, _, _ = make(ghost, [[use(1, "give_up", {"reason": "a"})]], instructions="Never email anyone.")
    s.run_task("x")
    assert "Never email anyone." in s.system[-1]["text"]
    assert s.system[-1].get("cache_control") and sum(1 for b in s.system if "cache_control" in b) == 1


def test_careful_speed_puts_the_strong_model_on_every_turn(ghost):
    see = lambda i: use(i, "ghost_see", {"window": "Invoice Editor"})  # noqa: E731
    strong = Tagged("strong", [[see(1)], [see(2)], [use(3, "finish", {"summary": "ok", "checks": GOOD_CHECK})]])
    fast = Tagged("fast", [])
    models = []
    s, _, _, _ = make(ghost, RoutedBrain(fast, strong), speed="careful")
    s.listeners.append(lambda k, row: models.append(row["model"]) if k == "model" else None)
    s.run_task("x")
    assert len(models) >= 3 and set(models) == {"strong"}  # fast never runs


def test_double_esc_stops_but_injected_and_slow_presses_do_not():
    t = [0.0]
    fired = []
    tap = DoubleTap(lambda: fired.append(1), window_s=0.6, clock=lambda: t[0])
    tap.press(); t[0] = 0.3
    tap.press(injected=True)  # Ghost's own Escape never counts
    assert fired == []
    t[0] = 0.5
    assert tap.press() and fired == [1]
    t[0] = 2.0; tap.press(); t[0] = 3.0; tap.press()  # too slow
    assert fired == [1]


def test_settings_persist_and_ignore_garbage(tmp_path, monkeypatch):
    monkeypatch.setenv("GHOST_AGENT_HOME", str(tmp_path))
    assert settings.load() == settings.DEFAULTS
    settings.save({"mode": "guide", "speed": "careful", "instructions": "hi", "extra": 1})
    assert settings.load() == {"mode": "guide", "speed": "careful", "instructions": "hi"}
    settings.path().write_text('{"mode": 5}')
    assert settings.load()["mode"] == "do"


def test_panel_settings_endpoint_validates_and_persists(ghost):
    from panel import Panel

    s, _, _, _ = make(ghost, [])
    saved = []
    p = Panel(s, persist=saved.append)
    base, tok = p.url.split("/?")[0], p.token
    try:
        def post(body):
            req = urllib.request.Request(base + "/settings", data=json.dumps(body).encode(), method="POST",
                                         headers={"Content-Type": "application/json", "X-Ghost-Token": tok})
            try:
                with urllib.request.urlopen(req, timeout=5) as r:
                    return r.status, json.loads(r.read())
            except urllib.error.HTTPError as e:
                return e.code, json.loads(e.read())
        code, j = post({"mode": "guide", "instructions": "be brief"})
        assert code == 200 and j["mode"] == "guide" and j["applies"] == "now"
        assert saved[-1]["instructions"] == "be brief"
        assert post({"speed": "warp"})[0] == 400
        st = p.status()
        assert st["mode"] == "guide" and st["overlay"] is False and "routed" in st
    finally:
        p.close()


def test_context_note_skips_tools_the_server_does_not_offer(ghost):
    """Linux ghost-mcp has no ghost_session_state; the agent must not call it there."""
    s, _, _, _ = make(ghost, [[use(1, "give_up", {"reason": "x"})]])
    ghost.tools = [t for t in ghost.tools if t["name"] != "ghost_session_state"]
    called = []
    real = ghost.call
    ghost.call = lambda name, args=None, timeout=None: (called.append(name), real(name, args, timeout=timeout))[1]
    note = s._context_note()
    assert "ghost_session_state" not in called and "ghost_window" in called
    assert "ghost_session_state" not in note


def test_ghost_is_acting_covers_the_call_and_a_short_grace(ghost):
    import time as _t

    s, _, _, _ = make(ghost, [[use(1, "ghost_key", {"window": "Invoice Editor", "keys": "Escape"})],
                              [use(2, "give_up", {"reason": "x"})]])
    seen = []
    real = ghost.call
    ghost.call = lambda name, args=None, timeout=None: (seen.append((name, s.ghost_is_acting())),
                                                        real(name, args, timeout=timeout))[1]
    assert not s.ghost_is_acting()
    s.run_task("press escape")
    assert ("ghost_key", True) in seen
    _t.sleep(0.7)
    assert not s.ghost_is_acting()


def test_linux_prompt_tells_model_to_target_the_text_box():
    from controller import system_prompt
    assert 'role="edit"' in system_prompt("linux") and "index" in system_prompt("linux")
    for other in ("darwin", "win32"):
        assert "On Linux:" not in system_prompt(other)


def test_nested_tool_arguments_are_merged_only_when_unambiguous():
    from controller import _normalize_args
    props = {"window": {}, "predicate": {}, "name": {}, "role": {}, "text": {}}
    inner = {"window": "W", "predicate": "exists", "name": "OK"}
    assert _normalize_args("ghost_assert", {"tool": "ghost_assert", "arguments": inner}, props) == inner
    # Seen from qwen2.5:3b in CI: arguments nested beside the real keys.
    mixed = {"window": "W", "predicate": "value-equals", "arguments": {"name": "Name", "text": "Ada"}}
    assert _normalize_args("ghost_assert", mixed, props) == {"window": "W", "predicate": "value-equals",
                                                              "name": "Name", "text": "Ada"}
    other = {"tool": "ghost_act", "arguments": inner}
    assert _normalize_args("ghost_assert", other, props) == other  # names a different tool
    clash = {"window": "X", "arguments": inner}
    assert _normalize_args("ghost_assert", clash, props) == clash  # two different windows: let it fail
    real = {"arguments": {"a": 1}}
    assert _normalize_args("t", real, {"arguments": {}}) == real  # the tool really takes "arguments"


def test_linux_act_with_name_and_role_targets_the_role():
    from controller import _normalize_args
    props = {"name": {}, "role": {}, "index": {}, "text_input": {}}
    call = {"window": "W", "name": "Name", "role": "edit", "action": "type", "text_input": "Ada"}
    assert _normalize_args("ghost_act", call, props, "linux")["index"] == 0
    assert "index" not in _normalize_args("ghost_act", call, props, "win32")
    assert "index" not in _normalize_args("ghost_act", call, props, "darwin")
    assert _normalize_args("ghost_act", {**call, "index": 2}, props, "linux")["index"] == 2
    assert "index" not in _normalize_args("ghost_act", {"name": "Name", "action": "click"}, props, "linux")


def test_check_reads_inside_the_server_envelope():
    from controller import _check_passed
    from ghost_mcp import ToolResult
    ok = ToolResult(name="ghost_assert", ok=True, text="", data={"ok": True, "data": {"ok": True, "passed": True}})
    bad = ToolResult(name="ghost_assert", ok=True, text="", data={"ok": True, "data": {"ok": True, "passed": False}})
    assert _check_passed(ok) and not _check_passed(bad)
