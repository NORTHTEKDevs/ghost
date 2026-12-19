"""A real model drives the real ghost-mcp on a real app, and Ghost checks the result.

  GHOST_MCP=target/debug/ghost-mcp GHOST_AGENT_LIVE_MODEL=ollama:qwen2.5:3b \
    python ghost-agent/tests/live_model_check.py

Expects a window titled GhostAgentCheck with a Name text box: on Linux CI opens
one with zenity, on macOS it builds tests/apps/GhostAgentCheck.swift. The agent is told to type a name into it. Passing needs both:
the agent reports the task verified by its own checks, and an independent
ghost_assert, run here after the agent has exited, finds the value in the app.
It asks for role=edit: zenity's "Name" label comes before the "Name" box.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile

AGENT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, AGENT)

from ghost_mcp import GhostMCP, find_ghost_exe  # noqa: E402
from controller import _check_passed  # noqa: E402

WINDOW, FIELD, VALUE = "GhostAgentCheck", "Name", "Ada Lovelace"
TASK = f"In the window titled {WINDOW}, type {VALUE} into the {FIELD} field. Do not press OK or close the window."


def main() -> int:
    model = os.environ.get("GHOST_AGENT_LIVE_MODEL", "ollama:qwen2.5:3b")
    exe = find_ghost_exe()
    trace = os.path.join(os.environ.get("RUNNER_TEMP") or tempfile.mkdtemp(), "live-model-trace.jsonl")
    print(f"model {model}\nghost-mcp {exe}\ntask: {TASK}\n", flush=True)
    cli = subprocess.run([sys.executable, os.path.join(AGENT, "agent.py"), "--task", TASK, "--model", model,
                          "--ghost", exe, "--approve", "auto", "--trace", trace, "--no-replay", "--no-overlay",
                          "--max-turns", os.environ.get("GHOST_AGENT_LIVE_TURNS", "14")],
                         stdin=subprocess.DEVNULL, timeout=float(os.environ.get("GHOST_AGENT_LIVE_TIMEOUT", "2400")))
    rows = [json.loads(line) for line in open(trace, encoding="utf-8")]
    print("\n--- what the model did")
    for r in rows:
        if r["kind"] == "tool":
            print(f"  {r['name']} {json.dumps(r.get('args'))[:220]} -> {'ok' if r.get('ok') else 'error'}"
                  f"{'' if r.get('verified') is None else ' verified=' + str(r['verified'])}"
                  f"{'  ' + str(r.get('error'))[:200] if r.get('error') else ''}")
        elif r["kind"] in ("model",):
            print(f"  [model turn {r.get('ms', 0) / 1000:.1f}s, first token {(r.get('first_token_ms') or 0) / 1000:.1f}s]")
        elif r["kind"] in ("check", "task_end"):
            print(f"  {r['kind']}: {json.dumps({k: v for k, v in r.items() if k not in ('t', 'kind')})[:400]}")
    ends = [r for r in rows if r["kind"] == "task_end"]
    status = ends[-1]["status"] if ends else "none"

    g = GhostMCP([exe]).initialize()
    try:
        r = g.call("ghost_assert", {"window": WINDOW, "predicate": "value-equals", "name": FIELD, "role": "edit",
                                     "text": VALUE},
                   timeout=60)
        independent = r.ok and _check_passed(r) and '"passed":true' in r.text.replace(" ", "")
        print(f"\nindependent ghost_assert: {r.text[:400]}")
    finally:
        g.close()
    print(f"\nagent status: {status} (exit {cli.returncode}); independent check: {'passed' if independent else 'failed'}")
    return 0 if status == "verified" and independent else 1


if __name__ == "__main__":
    sys.exit(main())
