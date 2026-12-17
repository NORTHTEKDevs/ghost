"""ghost-agent: a live, interruptible desktop agent on Ghost.

  python agent.py                          # live session: type a task, steer or /stop while it runs
  python agent.py --task "Approve INV-2041 in Invoice Editor"
  python agent.py --tasks tasks.json       # batch (JSON array of {id, title, detail}, file or URL)

While a task runs, type a new instruction and press Enter to redirect the agent
(the turn in progress is dropped), or type /stop (or press Ctrl+C) to halt
Ghost at once. On Windows, macOS and Linux (X11), pressing Esc twice in any app also stops
it. On Windows, Ctrl+Alt+G is Ghost's own physical emergency stop as well.

  python agent.py --ui --guide             # Show me: Ghost points, you click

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

from controller import Console, RoutedBrain, ScriptedBrain, Session  # noqa: E402
from ghost_mcp import GhostMCP, find_ghost_exe  # noqa: E402
from openai_brain import is_local, make_brain, parse_model  # noqa: E402

DEFAULT_MODEL = os.environ.get("GHOST_AGENT_MODEL", "claude-sonnet-4-6")
DEFAULT_FAST_MODEL = os.environ.get("GHOST_AGENT_FAST_MODEL", "claude-haiku-4-5")


def default_toolset(model: str) -> str:
    """Local models get the desktop-only set; they do far better with fewer tools to choose from."""
    return "lean" if is_local(model) else "core"


def pick_fast_model(model: str, fast: str | None) -> str:
    """The Claude fast model pairs only with a Claude main model.

    Choosing, say, --model ollama:qwen3:8b means every turn stays on that
    model unless a fast model is named too, so a local run never quietly
    sends turns to a cloud API.
    """
    if fast is not None:
        return fast
    return DEFAULT_FAST_MODEL if parse_model(model)[0] == "anthropic" else "none"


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


def routed(args) -> bool:
    return bool(args.fast_model) and args.fast_model.lower() != "none" and args.fast_model != args.model


def describe_models(args) -> str:
    text = f"{args.fast_model} (fast) + {args.model} (plans, recovers)" if routed(args) else args.model
    models = [args.model] + ([args.fast_model] if routed(args) else [])
    return text + (", on this machine" if all(is_local(m) for m in models) else "")


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = p.add_mutually_exclusive_group()
    src.add_argument("--task", help="Run one task and exit")
    src.add_argument("--tasks", help="JSON task list (file or URL), run in order")
    p.add_argument("--ghost", help="Path to ghost-mcp (default: $GHOST_MCP, PATH, ../target)")
    p.add_argument("--model", default=DEFAULT_MODEL,
                   help="Strong model: plans, and takes over after a miss. Claude by default; also "
                        "openai:<model>, openrouter:<model>, ollama:<model>, lmstudio:<model>, local:<model>")
    p.add_argument("--fast-model", default=None,
                   help="Fast model for routine turns; 'none' uses --model for every turn "
                        "(default: claude-haiku-4-5 with a Claude --model, otherwise none)")
    p.add_argument("--ui", action="store_true", help="Open the control panel (live feed, stop, approvals, voice)")
    p.add_argument("--port", type=int, default=0, help="Control panel port (default: random)")
    p.add_argument("--voice-model", default="base.en",
                   help="Local faster-whisper model for push-to-talk, or 'off' (default base.en)")
    p.add_argument("--guide", action="store_true",
                   help="Show me mode: Ghost points at each control and waits for you to do it")
    p.add_argument("--speed", choices=["fast", "careful"],
                   help="fast: quick model for routine turns; careful: the strong model takes every turn")
    p.add_argument("--instructions", help="Standing instructions added to every task (saved for next time)")
    p.add_argument("--no-replay", action="store_true",
                   help="Always use the model, even for a task that has a saved verified recipe")
    p.add_argument("--no-overlay", action="store_true", help="Do not draw pointing rings on the screen")
    p.add_argument("--no-global-stop", action="store_true", help="Do not install the system-wide double-Esc stop")
    p.add_argument("--no-watch", action="store_true", help="Do not attach UI changes to each action result")
    p.add_argument("--approve", choices=["ask", "auto", "dry-run"], default="ask",
                   help="ask (default): confirm shell, flows, network and window-close; auto: never ask; "
                        "dry-run: read-only tools run, every action is refused")
    p.add_argument("--dry-run", action="store_true", help="Same as --approve dry-run")
    p.add_argument("--toolset", choices=["lean", "core", "all"], default=None,
                   help="lean: desktop apps only; core: plus browser tabs, shell, flows; all: everything "
                        "Ghost offers (default: lean for local models, core otherwise)")
    p.add_argument("--max-turns", type=int, default=40)
    p.add_argument("--allow-unverified", action="store_true",
                   help="Accept finish even when its checks fail (reported as unverified)")
    p.add_argument("--trace", default="ghost-agent-trace.jsonl")
    p.add_argument("--mock", action="store_true", help="Canned model turns, no API call")
    args = p.parse_args()
    args.fast_model = pick_fast_model(args.model, args.fast_model)
    args.toolset = args.toolset or default_toolset(args.model)

    ghost = GhostMCP([find_ghost_exe(args.ghost)]).initialize()
    if args.mock:
        brain = mock_brain()
    elif routed(args):
        brain = RoutedBrain(make_brain(args.fast_model), make_brain(args.model))
    else:
        brain = make_brain(args.model)
    import settings as saved
    from overlay import make_overlay

    prefs = saved.load()
    if args.guide:
        prefs["mode"] = "guide"
    if args.speed:
        prefs["speed"] = args.speed
    if args.instructions is not None:
        prefs["instructions"] = args.instructions
        saved.save(prefs)
    if sys.platform == "darwin" and not (args.no_overlay and args.no_global_stop):
        import mac_helper  # one helper process draws the ring and listens for Esc

        pid = getattr(getattr(ghost, "proc", None), "pid", None)
        mac_helper.start(overlay=not args.no_overlay, stop=not args.no_global_stop,
                         ghost_pids=(pid,) if pid else (), prompt=not os.environ.get("CI"))
    overlay = None if args.no_overlay else make_overlay()
    from recipes import Recipes
    console = Console()
    session = Session(ghost, brain, console, policy_mode="dry-run" if args.dry_run else args.approve,
                      toolset=args.toolset, max_turns=args.max_turns, trace_path=args.trace,
                      allow_unverified=args.allow_unverified, watch=not args.no_watch, overlay=overlay,
                      mode=prefs["mode"], speed=prefs["speed"], instructions=prefs["instructions"],
                      recipes=Recipes(), replay=not args.no_replay)
    if not args.no_global_stop:
        from hotkey import start_global_stop

        session.global_stop = start_global_stop(session)
        note = getattr(start_global_stop, "last_error", "")
        if note and sys.platform == "darwin":
            print(f"[stop] {note}. Esc in the panel, /stop and Ctrl+C still work.", file=sys.stderr)
    session.models = "mock" if args.mock else describe_models(args)
    panel = None
    if args.ui:
        import voice
        from panel import Panel

        transcriber = None
        if args.voice_model != "off" and voice.available():
            transcriber = voice.Transcriber(args.voice_model)
        panel = Panel(session, port=args.port, transcriber=transcriber, persist=saved.save)
        panel.open()
        console.say(f"Control panel: {panel.url}\n" + ("" if transcriber else
                    "Voice is off (pip install faster-whisper to enable push-to-talk).\n"))
    info = ghost.server_info
    console.say(f"ghost-agent on {info.get('name', 'ghost')} {info.get('version', '')}, "
                f"{len(session.tools)} tools, model {'mock' if args.mock else describe_models(args)}, "
                f"mode {prefs['mode']}, speed {prefs['speed']}"
                f"{', Esc Esc stops from anywhere' if getattr(session, 'global_stop', False) else ''}\n")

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
        if panel:
            panel.close()
        ghost.close()
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
