"""ghost-agent: a live, interruptible desktop agent on Ghost.

  python agent.py                          # live session: type a task, steer or /stop while it runs
  python agent.py --task "Approve INV-2041 in Invoice Editor"
  python agent.py --tasks tasks.json       # batch (JSON array of {id, title, detail}, file or URL)

While a task runs, type a new instruction and press Enter to redirect the agent
(the turn in progress is dropped), or type /stop (or press Ctrl+C) to halt
Ghost at once. Ctrl+Alt+G is Ghost's own physical emergency stop.

A task is reported done only when the model's completion checks (ghost_assert,
ghost_wait, ...) pass when run against the app. Every model turn and tool call
is timed in the trace file (JSONL).
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from controller import AnthropicBrain, Console, ScriptedBrain, Session
from ghost_mcp import GhostMCP, find_ghost_exe

DEFAULT_MODEL = os.environ.get("GHOST_AGENT_MODEL", "claude-sonnet-4-6")


def load_tasks(source: str) -> list[str]:
    if source.startswith(("http://", "https://")):
        with urllib.request.urlopen(source, timeout=30) as r:
            items = json.loads(r.read())
    else:
        with open(source, encoding="utf-8") as f:
            items = json.load(f)
    out = []
    for t in items:
        if isinstance(t, str):
            out.append(t)
        else:
            out.append(f"{t.get('title', '')}. {t.get('detail', '')}".strip(". "))
    return out


def mock_brain() -> ScriptedBrain:
    """A canned run for checking the wiring without an API key."""
    return ScriptedBrain([
        [{"type": "text", "text": "Listing windows."},
         {"type": "tool_use", "id": "m1", "name": "ghost_window", "input": {"op": "list"}}],
        [{"type": "tool_use", "id": "m2", "name": "give_up", "input": {"reason": "mock run: wiring checked"}}],
    ])


def summarize(trace_path: str) -> str:
    try:
        rows = [json.loads(l) for l in open(trace_path, encoding="utf-8")]
    except OSError:
        return ""
    model = [r["ms"] for r in rows if r["kind"] == "model" and not r.get("cancelled")]
    ftok = [r["first_token_ms"] for r in rows if r["kind"] == "model" and r.get("first_token_ms")]
    tools = [r["ms"] for r in rows if r["kind"] == "tool"]
    unver = sum(1 for r in rows if r["kind"] == "tool" and r.get("verified") is False)
    ends = [r for r in rows if r["kind"] == "task_end"]

    def med(xs):
        xs = sorted(xs)
        return xs[len(xs) // 2] if xs else 0

    by = {}
    for e in ends:
        by[e["status"]] = by.get(e["status"], 0) + 1
    return (f"tasks: {by}  model turns: {len(model)} (median {med(model):.0f}ms, first token {med(ftok):.0f}ms)  "
            f"tool calls: {len(tools)} (median {med(tools):.0f}ms, {unver} not verified)  trace: {trace_path}")


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = p.add_mutually_exclusive_group()
    src.add_argument("--task", help="Run one task and exit")
    src.add_argument("--tasks", help="JSON task list (file or URL), run in order")
    p.add_argument("--ghost", help="Path to ghost-mcp (default: $GHOST_MCP, PATH, ../target)")
    p.add_argument("--model", default=DEFAULT_MODEL)
    p.add_argument("--approve", choices=["ask", "auto", "dry-run"], default="ask",
                   help="ask (default): confirm shell, flows, network and window-close; auto: never ask; "
                        "dry-run: read-only tools run, every action is refused")
    p.add_argument("--dry-run", action="store_true", help="Same as --approve dry-run")
    p.add_argument("--toolset", choices=["core", "all"], default="core")
    p.add_argument("--max-turns", type=int, default=40)
    p.add_argument("--allow-unverified", action="store_true",
                   help="Accept finish even when its checks fail (reported as unverified)")
    p.add_argument("--trace", default="ghost-agent-trace.jsonl")
    p.add_argument("--mock", action="store_true", help="Canned model turns, no API call")
    args = p.parse_args()

    ghost = GhostMCP([find_ghost_exe(args.ghost)]).initialize()
    brain = mock_brain() if args.mock else AnthropicBrain(args.model)
    console = Console()
    session = Session(ghost, brain, console, policy_mode="dry-run" if args.dry_run else args.approve,
                      toolset=args.toolset, max_turns=args.max_turns, trace_path=args.trace,
                      allow_unverified=args.allow_unverified)
    info = ghost.server_info
    console.say(f"ghost-agent on {info.get('name', 'ghost')} {info.get('version', '')}, "
                f"{len(session.tools)} tools, model {args.model if not args.mock else 'mock'}\n")

    failures = 0
    try:
        if args.task or args.tasks:
            tasks = [args.task] if args.task else load_tasks(args.tasks)
            for i, t in enumerate(tasks, 1):
                console.say(f"\n=== {i}/{len(tasks)}: {t}\n")
                o = session.run_task(t)
                failures += o.status != "verified"
                if o.status == "stopped":
                    break
        else:
            console.say("Type a task. While it runs: type to steer, /stop to halt. Ctrl+D to quit.\n")
            while True:
                console.say("\nghost> ")
                line = session.idle_lines.get()
                if line is None:
                    break
                if line.strip():
                    try:
                        o = session.run_task(line.strip())
                        console.say(f"[{o.status}] {o.turns} turns, {o.seconds}s\n")
                    except KeyboardInterrupt:
                        session.interrupt(hard=True)
    except KeyboardInterrupt:
        session.interrupt(hard=True)
        failures += 1
    finally:
        console.say("\n" + summarize(args.trace) + "\n")
        ghost.close()
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
