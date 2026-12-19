"""Replay of verified tasks, follow-up memory, and look-while-you-talk."""
import os
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
sys.path.insert(0, HERE)

from controller import ScriptedBrain  # noqa: E402
from recipes import Recipes, normalize  # noqa: E402
from test_agent import APPROVE, GOOD_CHECK, calls, ghost, make, use  # noqa: E402,F401

SEE = use(9, "ghost_see", {"window": "Invoice Editor"})
FINISH = use(2, "finish", {"summary": "INV-2041 approved", "checks": GOOD_CHECK})


def test_a_verified_task_replays_without_the_model(ghost, tmp_path):
    rec = Recipes(tmp_path / "r.json")
    brain = ScriptedBrain([[SEE, APPROVE], [FINISH]])
    s, _, _, _ = make(ghost, brain, recipes=rec)
    saved = []
    s.listeners.append(lambda k, row: saved.append(row) if k == "recipe_saved" else None)
    assert s.run_task("Approve INV-2041 in Invoice Editor").status == "verified"
    assert saved and saved[0]["steps"] == 1  # the read-only look is not part of the recipe
    turns_before = len(brain.seen)

    again = s.run_task("approve inv-2041 in invoice editor!")  # same task, different case and punctuation
    assert again.status == "verified" and again.turns == 0
    assert len(brain.seen) == turns_before  # no model call at all
    assert sum(1 for c in calls(ghost) if c.get("call") == "ghost_act") == 2
    assert Recipes(tmp_path / "r.json").get("Approve INV-2041 in Invoice Editor")["replays"] == 1


def test_a_replay_whose_checks_fail_hands_over_to_the_model(ghost, tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("approve it", [{"name": "ghost_act", "args": {"window": "Invoice Editor", "name": "Nope", "action": "click"}}],
            GOOD_CHECK, 3.0)
    brain = ScriptedBrain([[APPROVE], [FINISH]])
    s, _, _, _ = make(ghost, brain, recipes=rec)
    ends = []
    s.listeners.append(lambda k, row: ends.append(row) if k == "replay_end" else None)
    o = s.run_task("approve it")
    assert ends == [ends[0]] and ends[0]["ok"] is False and ends[0]["reason"] == "checks failed"
    first = brain.seen[0][0]["content"][0]["text"]
    assert "checks did not pass" in first and "Look at the app" in first
    assert o.status == "verified" and o.turns == 2


def test_replay_still_asks_before_risky_steps(ghost, tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("log it", [{"name": "ghost_shell", "args": {"cmd": "echo hi"}}], GOOD_CHECK, 1.0)
    s, _, console, _ = make(ghost, ScriptedBrain([[use(3, "give_up", {"reason": "denied"})]]), recipes=rec)
    asks = []
    s.listeners.append(lambda k, row: (asks.append(row), console.lines.put("n")) if k == "ask" else None)
    s.run_task("log it")
    assert asks and asks[0]["tool"] == "ghost_shell"
    assert not any(c.get("call") == "ghost_shell" for c in calls(ghost))


def test_redirected_tasks_are_not_saved_as_recipes(ghost, tmp_path):
    rec = Recipes(tmp_path / "r.json")
    s, _, _, _ = make(ghost, ScriptedBrain([[APPROVE], [FINISH]]), recipes=rec)

    def flag(k, row):
        if k == "tool":
            s._steered = True
    s.listeners.append(flag)
    s.run_task("approve")
    assert rec.get("approve") is None


def test_follow_ups_see_what_happened_earlier(ghost):
    brain = ScriptedBrain([[APPROVE], [FINISH], [use(5, "give_up", {"reason": "demo"})]])
    s, _, _, _ = make(ghost, brain)
    s.run_task("Approve INV-2041 in Invoice Editor")
    s.run_task("now do the same for INV-2042")
    first = brain.seen[-1][0]["content"][0]["text"]
    assert "Earlier in this session" in first
    assert "Approve INV-2041 in Invoice Editor -> verified: INV-2041 approved (window: Invoice Editor)" in first


def test_normalize_is_stable():
    assert normalize("  Approve INV-2041, please! ") == normalize("approve inv-2041 please")


class Words:
    def __init__(self):
        self.next = "approve the invoice in"

    def transcribe(self, audio, ctype):
        return self.next


def test_ghost_looks_while_you_talk_and_acts_only_after(ghost):
    from panel import Panel

    held = use(1, "ghost_act", {"window": "Invoice Editor", "name": "Approve", "action": "click"})
    brain = ScriptedBrain([[SEE, held], [APPROVE | {"id": "t7"}], [FINISH]])
    s, _, _, _ = make(ghost, brain)
    events = []
    s.listeners.append(lambda k, row: events.append((k, row)))
    tr = Words()
    p = Panel(s, transcriber=tr)
    loop = threading.Thread(target=lambda: s.run_task(s.idle_lines.get(timeout=5)), daemon=True)
    try:
        s.pause()  # mic down
        assert p.partial(b"a", "audio/webm")["started"] is True
        loop.start()
        for _ in range(200):  # the model reads the window while the human is still talking
            if any(c.get("call") == "ghost_see" for c in calls(ghost)):
                break
            time.sleep(0.02)
        time.sleep(0.2)
        assert any(c.get("call") == "ghost_see" for c in calls(ghost))
        assert not any(c.get("call") == "ghost_act" for c in calls(ghost))  # acting waits for the end of speech
        p.finish_utterance("approve the invoice in Invoice Editor and nothing else")
        loop.join(10)
    finally:
        p.close()
    steers = [r for k, r in events if k == "steer"]
    assert steers and steers[0]["source"] == "voice"
    acts = [c for c in calls(ghost) if c.get("call") == "ghost_act"]
    assert len(acts) == 1  # the click planned on the partial sentence was dropped, the final plan ran
    assert s.history[-1]["task"] == "approve the invoice in Invoice Editor and nothing else"


# -- same task, different values ------------------------------------------------
from recipes import template, values  # noqa: E402

OPEN = use(11, "ghost_act", {"window": "Invoice Editor", "name": "Invoice", "action": "type", "text_input": "INV-2041"})
INV_CHECK = [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Invoice", "text": "INV-2041"}},
             GOOD_CHECK[0]]
FINISH_INV = use(12, "finish", {"summary": "INV-2041 approved", "checks": INV_CHECK})


def test_values_and_templates():
    assert values('Rename "Acme Corp" to "Acme Inc" on 3/15.') == ["Acme Corp", "Acme Inc", "3/15"]
    assert template("Approve INV-2041 in Invoice Editor") == template("approve INV-77 in invoice editor!")
    assert values("approve it") == []


def test_a_new_value_replays_the_recipe_with_the_value_swapped(ghost, tmp_path):
    rec = Recipes(tmp_path / "r.json")
    brain = ScriptedBrain([[OPEN, APPROVE], [FINISH_INV]])
    s, _, _, _ = make(ghost, brain, recipes=rec)
    starts = []
    s.listeners.append(lambda k, row: starts.append(row) if k == "replay_start" else None)
    assert s.run_task("Approve INV-2041 in Invoice Editor").status == "verified"
    seen = len(brain.seen)

    o = s.run_task("Approve INV-2042 in Invoice Editor")
    assert o.status == "verified" and o.turns == 0 and len(brain.seen) == seen
    assert starts[-1]["adapted"] == {"INV-2041": "INV-2042"}
    typed = [c["args"]["text_input"] for c in calls(ghost) if c.get("call") == "ghost_act" and c["args"].get("action") == "type"]
    assert typed == ["INV-2041", "INV-2042"]
    asserted = [c["args"].get("text") for c in calls(ghost) if c.get("call") == "ghost_assert"]
    assert "INV-2042" in asserted  # the check proved the new value, not the old one
    assert "INV-2042" in o.summary
    assert rec.get("Approve INV-2041 in Invoice Editor")["replays"] == 1  # counted on the recipe it came from


def test_a_value_the_app_never_saw_keeps_the_recipe_exact(tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("Approve INV-2041 in Invoice Editor", [{"name": "ghost_act", "args": APPROVE["input"]}],
            GOOD_CHECK, 1.0)
    assert rec.get("Approve INV-2041 in Invoice Editor") is not None
    assert rec.get("Approve INV-2042 in Invoice Editor") is None  # clicking Approve again would not touch INV-2042


def test_checks_that_ignore_the_value_keep_the_recipe_exact(tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("Approve INV-2041 in Invoice Editor", [{"name": "ghost_act", "args": OPEN["input"]}], GOOD_CHECK, 1.0)
    assert rec.get("Approve INV-2042 in Invoice Editor") is None


def test_a_new_value_is_never_pasted_into_a_shell_command(tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("archive report-2041", [{"name": "ghost_shell", "args": {"cmd": "mv report-2041 old/"}}],
            [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Last", "text": "report-2041"}}], 1.0)
    assert rec.get("archive report-2041") is not None
    assert rec.get("archive x;rm-2042") is None


def test_longer_values_are_not_split(tmp_path):
    rec = Recipes(tmp_path / "r.json")
    rec.put("open 41", [{"name": "ghost_act", "args": {"name": "Invoice", "action": "type", "text_input": "41 and 410"}}],
            [{"tool": "ghost_assert", "arguments": {"predicate": "value-equals", "name": "Invoice", "text": "41"}}], 1.0)
    r = rec.get("open 52")
    assert r["steps"][0]["args"]["text_input"] == "52 and 410"


def test_the_panel_lists_and_forgets_saved_tasks(ghost, tmp_path):
    import json as _json
    import urllib.request

    from panel import Panel

    rec = Recipes(tmp_path / "r.json")
    rec.put("approve it", [{"name": "ghost_act", "args": APPROVE["input"]}], GOOD_CHECK, 1.0)
    rec.put("Approve INV-2041 in Invoice Editor", [{"name": "ghost_act", "args": OPEN["input"]}], INV_CHECK, 1.0)
    s, _, _, _ = make(ghost, ScriptedBrain([]), recipes=rec)
    p = Panel(s)
    base = p.url.split("/?")[0]
    try:
        def req(path, body=None):
            r = urllib.request.Request(f"{base}{path}?t={p.token}",
                                       data=None if body is None else _json.dumps(body).encode(), method="POST" if body is not None else "GET")
            return _json.loads(urllib.request.urlopen(r, timeout=5).read())
        got = req("/recipes")
        assert [i["task"] for i in got["items"]] == ["Approve INV-2041 in Invoice Editor", "approve it"]
        assert got["items"][0]["general"] is True and got["items"][1]["general"] is False
        assert "args" not in _json.dumps(got)  # typed text never leaves the store through the list
        assert req("/recipes/forget", {"task": "approve it"})["forgot"] == 1
        assert req("/recipes/forget", {"all": True})["forgot"] == 1
        assert Recipes(tmp_path / "r.json").list() == []
    finally:
        p.close()
