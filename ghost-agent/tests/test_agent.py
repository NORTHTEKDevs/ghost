"""End-to-end tests of ghost-agent against a fake ghost-mcp (no API key, no desktop)."""
import json
import os
import sys
import threading
import time

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

from controller import Console, RoutedBrain, ScriptedBrain, Session, Turn
from ghost_mcp import GhostMCP


@pytest.fixture
def ghost(tmp_path):
    log = tmp_path / "calls.jsonl"
    g = GhostMCP([sys.executable, os.path.join(HERE, "fake_ghost.py")],
                 env={**os.environ, "FAKE_GHOST_LOG": str(log)}).initialize()
    g.log_path = log
    yield g
    g.close()


def calls(g):
    if not g.log_path.exists():
        return []
    return [json.loads(l) for l in g.log_path.read_text().splitlines()]


class Out:
    def __init__(self):
        self.buf = []

    def __call__(self, s):
        self.buf.append(s)

    @property
    def text(self):
        return "".join(self.buf)


def make(ghost, turns, **kw):
    out = Out()
    console = Console(out=out, read_stdin=False)
    brain = turns if not isinstance(turns, list) else ScriptedBrain(turns)
    s = Session(ghost, brain, console, trace_path=None, **kw)
    return s, brain, console, out


def use(i, name, inp):
    return {"type": "tool_use", "id": f"t{i}", "name": name, "input": inp}


APPROVE = use(1, "ghost_act", {"window": "Invoice Editor", "name": "Approve", "action": "click"})
GOOD_CHECK = [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Status", "text": "Approved"}}]


def test_mcp_handshake_is_spec_shaped(ghost):
    assert ghost.server_info["name"] == "fake-ghost"
    assert {t["name"] for t in ghost.tools} >= {"ghost_see", "ghost_act"}
    assert {"notify": "notifications/initialized"} in calls(ghost)


def test_screenshot_base64_becomes_an_image_block(ghost):
    r = ghost.call("ghost_screenshot", {})
    assert r.images == [{"media_type": "image/jpeg", "data": "AAAA"}]
    assert "jpeg_base64" not in r.text


def test_stop_is_answered_while_a_call_is_in_flight(ghost):
    fut = ghost.request_async("tools/call", {"name": "ghost_wait", "arguments": {"for": "ms", "ms": 5000}})
    time.sleep(0.2)
    t0 = time.time()
    ghost.stop()
    msg = fut.result(timeout=3)
    assert time.time() - t0 < 2
    assert msg["result"].get("isError")  # the wait was cut short by the stop


def test_verified_finish_completes_and_tool_results_reach_the_model(ghost):
    s, brain, _, out = make(ghost, [
        [APPROVE],
        [use(2, "finish", {"summary": "Approved INV-2041", "checks": GOOD_CHECK})],
    ])
    o = s.run_task("Approve the invoice")
    assert o.status == "verified"
    second_turn = brain.seen[1]
    results = [b for b in second_turn[-1]["content"] if b["type"] == "tool_result"]
    assert results and json.loads(results[0]["content"][0]["text"])["verified"] is True
    assert "[done (verified)]" in out.text


def test_failed_check_is_not_done_and_the_model_is_told_why(ghost):
    bad = [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Status", "text": "Approved"}}]
    s, brain, _, _ = make(ghost, [
        [use(1, "finish", {"summary": "claimed early", "checks": bad})],
        [APPROVE],
        [use(3, "finish", {"summary": "now really", "checks": GOOD_CHECK})],
    ])
    o = s.run_task("Approve the invoice")
    assert o.status == "verified" and o.summary == "now really"
    feedback = brain.seen[1][-1]["content"][0]
    assert feedback["is_error"] and "FAIL" in feedback["content"][0]["text"]


def test_finish_without_checks_is_rejected(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "finish", {"summary": "trust me", "checks": []})],
        [use(2, "give_up", {"reason": "ok"})],
    ])
    assert s.run_task("x").status == "gave_up"
    assert "no checks" in brain.seen[1][-1]["content"][0]["content"][0]["text"]


def test_check_tools_must_be_read_only_predicates(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "finish", {"summary": "sneaky", "checks": [{"tool": "ghost_act", "arguments": APPROVE["input"]}]})],
        [use(2, "give_up", {"reason": "ok"})],
    ])
    assert s.run_task("x").status == "gave_up"
    assert not any(c.get("call") == "ghost_act" for c in calls(ghost))


def test_shell_needs_approval_and_a_refusal_is_reported(ghost):
    s, brain, console, out = make(ghost, [
        [use(1, "ghost_shell", {"cmd": "rm -rf ~"})],
        [use(2, "give_up", {"reason": "refused"})],
    ])
    threading.Timer(0.3, lambda: console.lines.put("n")).start()
    s.run_task("clean up")
    assert "[approve] ghost_shell" in out.text
    assert not any(c.get("call") == "ghost_shell" for c in calls(ghost))
    assert "refused by the human" in json.dumps(brain.seen[1][-1])


def test_dry_run_runs_reads_but_refuses_actions(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "ghost_see", {"window": "Invoice Editor"}), APPROVE],
        [use(3, "give_up", {"reason": "dry"})],
    ], policy_mode="dry-run")
    s.run_task("x")
    names = [c.get("call") for c in calls(ghost)]
    assert "ghost_see" in names and "ghost_act" not in names


def test_auto_mode_runs_actions_without_asking(ghost):
    s, _, _, out = make(ghost, [[use(1, "ghost_shell", {"cmd": "echo hi"})], [use(2, "give_up", {"reason": "."})]],
                        policy_mode="auto")
    s.run_task("x")
    assert "[approve]" not in out.text
    assert any(c.get("call") == "ghost_shell" for c in calls(ghost))


class SlowBrain(ScriptedBrain):
    """First turn streams slowly so the human can steer mid-turn."""

    def turn(self, system, messages, tools, on_text, cancel):
        if not self.seen:
            self.seen.append(json.loads(json.dumps(messages)))
            for _ in range(100):
                if cancel.is_set():
                    return Turn([], "cancelled", 1, 1, cancelled=True)
                time.sleep(0.02)
            raise AssertionError("never steered")
        return super().turn(system, messages, tools, on_text, cancel)


def test_steering_mid_turn_drops_the_stale_turn_and_delivers_the_instruction(ghost):
    brain = SlowBrain([[use(2, "give_up", {"reason": "."})]])
    s, _, console, out = make(ghost, brain)
    threading.Timer(0.3, lambda: console.lines.put("actually reject it instead")).start()
    s.run_task("Approve the invoice")
    last_user = brain.seen[-1][-1]
    assert "NEW INSTRUCTION" in json.dumps(last_user) and "reject it instead" in json.dumps(last_user)
    assert all(m["role"] != brain.seen[-1][i - 1]["role"] for i, m in enumerate(brain.seen[-1]) if i)


def test_hard_stop_halts_a_running_tool_and_skips_the_rest(ghost):
    s, _, console, out = make(ghost, [[
        use(1, "ghost_wait", {"for": "ms", "ms": 5000}), APPROVE,
    ]], policy_mode="auto")
    threading.Timer(0.4, lambda: console.lines.put("/stop")).start()
    t0 = time.time()
    o = s.run_task("x")
    assert o.status == "stopped" and time.time() - t0 < 3
    names = [c.get("call") for c in calls(ghost)]
    assert "ghost_stop" in names and "ghost_act" not in names


def test_a_new_task_lifts_the_controllers_own_stop(ghost):
    ghost.stop()
    time.sleep(0.1)
    s, _, _, _ = make(ghost, [[APPROVE], [use(2, "finish", {"summary": "ok", "checks": GOOD_CHECK})]])
    assert s.run_task("x").status == "verified"


def test_only_the_newest_screenshot_stays_in_context(ghost):
    s, brain, _, _ = make(ghost, [
        [use(1, "ghost_screenshot", {})], [use(2, "ghost_screenshot", {})],
        [use(3, "give_up", {"reason": "."})],
    ])
    s.run_task("x")
    images = json.dumps(brain.seen[-1]).count('"type": "image"')
    assert images == 1


def test_controller_owns_stop_and_reset(ghost):
    s, _, _, _ = make(ghost, [])
    names = {t["name"] for t in s.tools}
    assert "ghost_stop" not in names and "ghost_reset" not in names
    assert {"finish", "ask_user", "give_up"} <= names


def test_each_action_result_carries_what_changed_in_the_window(ghost):
    s, brain, _, _ = make(ghost, [[APPROVE], [use(2, "give_up", {"reason": "."})]])
    s.run_task("x")
    result = brain.seen[1][-1]["content"][0]["content"][0]["text"]
    changes = json.loads(result)["changes"]
    assert changes["updated"] == [{"role": "edit", "name": "Status", "value": "Approved"}]


def test_watch_can_be_turned_off(ghost):
    s, brain, _, _ = make(ghost, [[APPROVE], [use(2, "give_up", {"reason": "."})]], watch=False)
    s.run_task("x")
    assert "changes" not in brain.seen[1][-1]["content"][0]["content"][0]["text"]
    assert not any(c.get("args", {}).get("mode") == "delta" for c in calls(ghost))


class Tagged(ScriptedBrain):
    def __init__(self, tag, turns):
        super().__init__(turns)
        self.tag = tag

    def turn(self, *a):
        t = super().turn(*a)
        t.model = self.tag
        return t


def test_routing_plans_strong_runs_fast_and_escalates_after_a_miss(ghost):
    miss = use(1, "ghost_act", {"window": "Invoice Editor", "name": "Nope", "action": "click"})
    see = use(2, "ghost_see", {"window": "Invoice Editor"})
    strong = Tagged("strong", [[miss], [see], [APPROVE | {"id": "t3"}]])
    fast = Tagged("fast", [[use(4, "finish", {"summary": "ok", "checks": GOOD_CHECK})]])
    models = []
    s, _, _, _ = make(ghost, RoutedBrain(fast, strong))
    s.listeners.append(lambda k, row: models.append(row["model"]) if k == "model" else None)
    assert s.run_task("x").status == "verified"
    # plan on strong; the unverified click keeps strong for two more turns; then fast
    assert models == ["strong", "strong", "strong", "fast"]


def test_events_stream_the_whole_task(ghost):
    s, _, _, _ = make(ghost, [[APPROVE], [use(2, "finish", {"summary": "ok", "checks": GOOD_CHECK})]])
    kinds = []
    s.listeners.append(lambda k, row: kinds.append(k))
    s.run_task("x")
    for k in ("task_start", "state", "model", "tool_start", "tool", "finish", "task_end"):
        assert k in kinds


def test_existence_only_checks_get_one_pushback(ghost):
    weak = [{"tool": "ghost_assert", "arguments": {"predicate": "element-exists", "name": "Approve"}}]
    s, brain, _, _ = make(ghost, [
        [use(1, "finish", {"summary": "s", "checks": weak})],
        [use(2, "finish", {"summary": "s", "checks": weak})],
    ])
    o = s.run_task("x")
    assert o.status == "verified" and len(brain.seen) == 2
    assert "only tests that an element exists" in json.dumps(brain.seen[1][-1])
