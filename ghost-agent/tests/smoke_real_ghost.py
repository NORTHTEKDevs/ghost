"""Smoke test against a real ghost-mcp build (CI runs it on Linux and Windows).

  GHOST_MCP=target/release/ghost-mcp python ghost-agent/tests/smoke_real_ghost.py

Checks that the agent and the real server agree, without a model or API key:
the MCP handshake, that the tools the agent relies on exist, that stop and
reset work, a scripted task through the CLI, and the panel's status endpoint.
It does not judge what Ghost sees on a headless runner; that is the engine's
own live suite.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import urllib.request

AGENT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, AGENT)

from controller import CORE_TOOLS, Console, ScriptedBrain, Session  # noqa: E402
from ghost_mcp import GhostMCP, find_ghost_exe  # noqa: E402

NEEDED = {"ghost_see", "ghost_act", "ghost_find", "ghost_key", "ghost_assert", "ghost_wait",
          "ghost_window", "ghost_stop", "ghost_reset"}


def check(cond: bool, what: str) -> None:
    print(("ok   " if cond else "FAIL ") + what, flush=True)
    if not cond:
        raise SystemExit(1)


def main() -> None:
    exe = find_ghost_exe()
    print(f"ghost-mcp: {exe}")
    g = GhostMCP([exe]).initialize()
    try:
        info = g.server_info
        check(bool(info.get("name")), f"handshake: {info.get('name')} {info.get('version', '')}")
        names = {t["name"] for t in g.tools}
        check(NEEDED <= names, f"server has the tools the agent needs (missing: {sorted(NEEDED - names)})")
        absent = sorted(CORE_TOOLS - names)
        print(f"note core tools this build does not offer (the agent skips them): {absent or 'none'}")

        if "ghost_session_state" in names:  # Windows and macOS; Linux does not offer it
            check(g.call("ghost_session_state", {}, timeout=30).ok, "ghost_session_state answers")
        g.call("ghost_stop", {"scope": "process"}, timeout=30)
        r = g.call("ghost_reset", {"scope": "process"}, timeout=30)
        check(r.ok, "ghost_stop then ghost_reset")

        brain = ScriptedBrain([[{"type": "tool_use", "id": "a", "name": "ghost_window", "input": {"op": "list"}}],
                               [{"type": "tool_use", "id": "b", "name": "give_up", "input": {"reason": "smoke"}}]])
        s = Session(g, brain, Console(out=lambda _: None, read_stdin=False), trace_path=None)
        rows = []
        s.listeners.append(lambda k, row: rows.append((k, row)))
        o = s.run_task("List the open windows")
        tool = [row for k, row in rows if k == "tool" and row.get("name") == "ghost_window"]
        check(o.status == "gave_up" and len(tool) == 1, f"a scripted task ran a real tool call ({o.status})")
        check(s.tools and all(t["name"] in names or t["name"] in ("finish", "give_up", "point_at", "ask_user") for t in s.tools),
              f"the model is offered {len(s.tools)} tools, all real or the agent's own")

        from panel import Panel

        p = Panel(s)
        try:
            base = p.url.split("/?")[0]
            st = json.loads(urllib.request.urlopen(f"{base}/status?t={p.token}", timeout=10).read())
            check("state" in st, "panel /status answers")
            html = urllib.request.urlopen(p.url, timeout=10).read()
            check(b"Tell Ghost what to do" in html, "panel page loads")
        finally:
            p.close()
    finally:
        g.close()

    trace = os.path.join(tempfile.mkdtemp(), "trace.jsonl")
    cli = subprocess.run([sys.executable, os.path.join(AGENT, "agent.py"), "--mock", "--task", "smoke",
                          "--ghost", exe, "--trace", trace, "--no-overlay", "--no-replay"],
                         capture_output=True, text=True, timeout=180, stdin=subprocess.DEVNULL)
    print(cli.stdout[-1500:])
    ends = [json.loads(line) for line in open(trace, encoding="utf-8") if '"task_end"' in line]
    check(bool(ends) and ends[-1].get("status") == "gave_up", "agent.py --mock ran a task end to end")
    print("smoke passed")


if __name__ == "__main__":
    main()
