"""The evaluation harness scores by re-observing, so a false claim of success fails."""
import argparse
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "eval"))

from controller import ScriptedBrain  # noqa: E402
from ghost_mcp import GhostMCP  # noqa: E402
from run_eval import run_one, write_reports  # noqa: E402

ARGS = argparse.Namespace(toolset="core", max_turns=10, trace=None, no_watch=False, verbose=False)
APPROVE = {"type": "tool_use", "id": "a1", "name": "ghost_act",
           "input": {"window": "Invoice Editor", "name": "Approve", "action": "click"}}
SCORE = [{"value_equals": {"window": "Invoice Editor", "name": "Status", "text": "Approved"}}]


def ghost():
    return GhostMCP([sys.executable, os.path.join(HERE, "fake_ghost.py")]).initialize()


def finish(checks):
    return [{"type": "tool_use", "id": "f1", "name": "finish", "input": {"summary": "done", "checks": checks}}]


def test_a_real_success_passes():
    g = ghost()
    brain = ScriptedBrain([[APPROVE], finish([{"tool": "ghost_assert", "arguments": {
        "predicate": "value-equals", "name": "Status", "text": "Approved"}}])])
    r = run_one(g, {"id": "ok", "prompt": "approve", "score": SCORE}, brain, ARGS, None)
    g.close()
    assert r["passed"] and r["claimed"] == "verified" and not r["false_claim"]
    assert r["tool_calls"] == 1 and r["turns"] == 2


def test_a_weak_self_check_does_not_fool_the_harness():
    g = ghost()
    # The agent "proves" success with a check that is true either way, twice (past the pushback).
    weak = [{"tool": "ghost_assert", "arguments": {"predicate": "element-exists", "name": "Approve"}}]
    brain = ScriptedBrain([finish(weak), finish(weak)])
    r = run_one(g, {"id": "lie", "prompt": "approve", "score": SCORE}, brain, ARGS, None)
    g.close()
    assert not r["passed"] and r["claimed"] == "verified" and r["false_claim"]


def test_a_steer_perturbation_reaches_the_agent():
    g = ghost()
    brain = ScriptedBrain([[{"type": "tool_use", "id": "s1", "name": "ghost_see", "input": {"window": "Invoice Editor"}}],
                           [APPROVE],
                           finish([{"tool": "ghost_assert", "arguments": {
                               "predicate": "value-equals", "name": "Status", "text": "Approved"}}])])
    task = {"id": "steer", "prompt": "look", "score": SCORE, "perturb": [{"after_tools": 1, "steer": "approve it now"}]}
    r = run_one(g, task, brain, ARGS, None)
    g.close()
    assert r["passed"]
    assert any("approve it now" in str(m) for m in brain.seen[-1])


def test_reports_are_written(tmp_path):
    rows = [{"task": "a", "passed": True, "claimed": "verified", "false_claim": False, "seconds": 1.0, "turns": 2,
             "tool_calls": 1, "unverified": 0, "model_ms_median": 1, "first_token_ms_median": 1, "tool_ms_median": 1,
             "checks": [], "error": None}]
    write_reports(rows, {"when": "now", "models": "mock", "watch": True, "ghost": "fake"}, tmp_path)
    assert "1/1 runs passed" in (tmp_path / "latest.md").read_text()
