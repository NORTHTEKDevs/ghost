#!/usr/bin/env python3
"""Agent-level evaluation: whole tasks, scored by re-observing the app.

Each task launches its own Ghost Testbed windows on the hidden desktop, runs
the full agent (model + controller) on a natural-language prompt, optionally
perturbs the run partway (a popup opens, the human changes the instruction),
then scores the result with its own Ghost calls. The agent's claim of success
is never the score; a task that says it is done but is not, fails.

    cargo build --release -p ghost-mcp -p ghost-testbed
    python ghost-agent/eval/run_eval.py                 # every task once
    python ghost-agent/eval/run_eval.py --runs 3 --only popup-interrupts

Writes eval/results/latest.json and latest.md. Exit 0 iff every run passed.
Windows: the tasks drive crates/ghost-testbed, which is Win32.
"""
from __future__ import annotations

import argparse
import json
import os
import statistics
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

from controller import Console, RoutedBrain, ScriptedBrain, Session  # noqa: E402
from openai_brain import is_local, make_brain, parse_model  # noqa: E402
from ghost_mcp import GhostMCP, find_ghost_exe  # noqa: E402


# --------------------------------------------------------------------------
# setup / scoring primitives (harness-side Ghost calls, never the agent's)
# --------------------------------------------------------------------------
def launch(g: GhostMCP, testbed: str, title: str, label: str | None) -> None:
    cmd = f'"{testbed}" --title "{title}"' + (f' --label "{label}"' if label else "")
    r = g.call("ghost_window", {"op": "launch", "exe": cmd})
    if not r.ok:
        raise RuntimeError(f"launch {title}: {r.text[:200]}")
    w = g.call("ghost_wait", {"for": "element", "name": "Increment", "window": title, "timeout_ms": 10000})
    if not w.ok or (isinstance(w.data, dict) and w.data.get("timed_out")):
        raise RuntimeError(f"{title} did not come up: {w.text[:200]}")
    g.call("ghost_window", {"op": "anchor", "clear": True})  # the agent finds windows itself


def titles(g: GhostMCP) -> list[str]:
    r = g.call("ghost_window", {"op": "list"})
    ws = r.data.get("windows", []) if isinstance(r.data, dict) else []
    return [w.get("name") or w.get("title") or "" for w in ws]


def window_title(g: GhostMCP, prefix: str) -> str | None:
    for t in titles(g):
        if t.startswith(prefix):
            return t
    return None


def score_one(g: GhostMCP, check: dict, outcome) -> tuple[bool, str]:
    (kind, a), = check.items()
    if kind == "status_in":
        return outcome.status in a, f"status={outcome.status}"
    if kind in ("title_contains", "title_lacks"):
        t = window_title(g, a["window"]) or ""
        ok = (a["text"] in t) if kind == "title_contains" else (a["text"] not in t and bool(t))
        return ok, f"title={t!r}"
    if kind == "value_equals":
        r = g.call("ghost_assert", {"predicate": "value-equals", "window": a["window"], "name": a["name"],
                                    "text": a["text"]})
        return r.ok and not (isinstance(r.data, dict) and r.data.get("passed") is False), r.text[:160]
    if kind == "element_exists":
        r = g.call("ghost_assert", {"predicate": "element-exists", "window": a["window"], "name": a["name"]})
        return r.ok, r.text[:160]
    raise ValueError(f"unknown score check {kind}")


def cleanup(g: GhostMCP, task: dict) -> None:
    for step in task.get("setup", []):
        if "launch" in step:
            title = window_title(g, step["launch"])
            if title:
                g.call("ghost_window", {"op": "state", "name": title, "state": "close"})
    g.call("ghost_desktop_close", {"id": "auto"})


# --------------------------------------------------------------------------
# one run
# --------------------------------------------------------------------------
def run_one(g: GhostMCP, task: dict, brain, args, testbed: str | None) -> dict:
    console = Console(out=(lambda s: print(s, end="", flush=True)) if args.verbose else (lambda s: None),
                      read_stdin=False)
    session = Session(g, brain, console, policy_mode="auto", toolset=args.toolset, max_turns=args.max_turns,
                      trace_path=args.trace, watch=not args.no_watch)
    rows: list[dict] = []
    session.listeners.append(lambda k, row: rows.append(row))

    # perturbations fire from the event stream, the way a real interruption lands
    acted = {"n": 0}
    pending = list(task.get("perturb", []))

    def on_event(kind, row):
        if kind != "tool":
            return
        acted["n"] += 1
        for p in list(pending):
            if acted["n"] >= p["after_tools"]:
                pending.remove(p)
                if "steer" in p:
                    session.console.lines.put(p["steer"])
                if "call" in p:
                    name, cargs = p["call"]
                    threading.Thread(target=g.call, args=(name, cargs), daemon=True).start()

    session.listeners.append(on_event)
    t0 = time.perf_counter()
    err = None
    try:
        if testbed:
            for step in task.get("setup", []):
                if "launch" in step:
                    launch(g, testbed, step["launch"], step.get("label"))
        outcome = session.run_task(task["prompt"])
        time.sleep(0.3)  # let a late perturbation land before scoring
        checks = [(c, *score_one(g, c, outcome)) for c in task["score"]]
    except Exception as e:  # a harness failure is a failed run, reported as such
        err = str(e)
        outcome, checks = None, []
    finally:
        if testbed:
            try:
                cleanup(g, task)
            except Exception:
                pass
    passed = err is None and all(ok for _, ok, _ in checks)
    model = [r for r in rows if r["kind"] == "model" and not r.get("cancelled")]
    tools = [r for r in rows if r["kind"] == "tool"]
    return {
        "task": task["id"],
        "passed": passed,
        "claimed": getattr(outcome, "status", None),
        "false_claim": bool(outcome and outcome.status == "verified" and not passed),
        "seconds": round(time.perf_counter() - t0, 2),
        "turns": len(model),
        "tool_calls": len(tools),
        "unverified": sum(1 for r in tools if r.get("verified") is False),
        "tool_errors": sum(1 for r in tools if not r.get("ok")),
        "escalations": sum(1 for r in rows if r["kind"] == "escalate"),
        "model_ms_median": round(statistics.median([r["ms"] for r in model]), 1) if model else None,
        "first_token_ms_median": round(statistics.median([r["first_token_ms"] for r in model if r.get("first_token_ms")]), 1)
        if any(r.get("first_token_ms") for r in model) else None,
        "tool_ms_median": round(statistics.median([r["ms"] for r in tools]), 1) if tools else None,
        "input_tokens": sum((r.get("usage") or {}).get("input_tokens", 0) for r in model),
        "cached_tokens": sum((r.get("usage") or {}).get("cache_read_input_tokens", 0) or 0 for r in model),
        "output_tokens": sum((r.get("usage") or {}).get("output_tokens", 0) for r in model),
        "checks": [{"check": c, "ok": ok, "detail": d} for c, ok, d in checks],
        "error": err,
    }


def write_reports(results: list[dict], meta: dict, out_dir: Path) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "latest.json").write_text(json.dumps({"meta": meta, "runs": results}, indent=1))
    passed = sum(r["passed"] for r in results)
    secs = [r["seconds"] for r in results]
    lines = [
        "# ghost-agent evaluation", "",
        f"{meta['when']} · models: {meta['models']} · watch: {meta['watch']} · ghost: {meta['ghost']}", "",
        f"**{passed}/{len(results)} runs passed**, median {statistics.median(secs):.1f} s per task, "
        f"{sum(r['false_claim'] for r in results)} false claims of success.", "",
        "| Task | Pass | Agent said | Seconds | Turns | Calls | Unverified | Model p50 | First token p50 | Action p50 |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for r in results:
        lines.append(f"| {r['task']} | {'yes' if r['passed'] else 'NO'} | {r['claimed']} | {r['seconds']} | {r['turns']} | "
                     f"{r['tool_calls']} | {r['unverified']} | {r['model_ms_median']} | {r['first_token_ms_median']} | "
                     f"{r['tool_ms_median']} |")
    fails = [r for r in results if not r["passed"]]
    if fails:
        lines += ["", "## Failures", ""]
        for r in fails:
            detail = r["error"] or "; ".join(f"{list(c['check'])[0]}: {c['detail']}" for c in r["checks"] if not c["ok"])
            lines.append(f"- {r['task']}: {detail}")
    (out_dir / "latest.md").write_text("\n".join(lines) + "\n")


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--ghost")
    p.add_argument("--tasks", default=str(HERE / "tasks.json"))
    p.add_argument("--only", action="append", help="Run only this task id (repeatable)")
    p.add_argument("--runs", type=int, default=1)
    p.add_argument("--model", default=os.environ.get("GHOST_AGENT_MODEL", "claude-sonnet-4-6"))
    p.add_argument("--fast-model", default=None,
                   help="default: claude-haiku-4-5 with a Claude --model, otherwise none")
    p.add_argument("--toolset", choices=["lean", "core", "all"], default=None,
                   help="lean: desktop apps only; core: plus browser tabs, shell, flows; all: everything "
                        "Ghost offers (default: lean for local models, core otherwise)")
    p.add_argument("--max-turns", type=int, default=30)
    p.add_argument("--no-watch", action="store_true")
    p.add_argument("--trace", default=None)
    p.add_argument("--out", default=str(HERE / "results"))
    p.add_argument("--verbose", "-v", action="store_true")
    p.add_argument("--mock", action="store_true", help="Use each task's 'script' turns (harness self-test)")
    args = p.parse_args()
    if args.fast_model is None:
        args.fast_model = (os.environ.get("GHOST_AGENT_FAST_MODEL", "claude-haiku-4-5")
                           if parse_model(args.model)[0] == "anthropic" else "none")
    args.toolset = args.toolset or ("lean" if is_local(args.model) else "core")

    tasks = json.loads(Path(args.tasks).read_text())
    if args.only:
        tasks = [t for t in tasks if t["id"] in args.only]
    exe = find_ghost_exe(args.ghost)
    testbed = None
    if not args.mock:
        tb = Path(exe).with_name("ghost-testbed.exe" if exe.endswith(".exe") else "ghost-testbed")
        if not tb.is_file():
            print(f"testbed not found next to {exe}: cargo build --release -p ghost-testbed", file=sys.stderr)
            return 2
        testbed = str(tb)

    routed = args.fast_model.lower() != "none" and args.fast_model != args.model
    results = []
    for task in tasks:
        for i in range(args.runs):
            g = GhostMCP([exe]).initialize()
            try:
                if args.mock:
                    brain = ScriptedBrain(task.get("script", []))
                elif routed:
                    brain = RoutedBrain(make_brain(args.fast_model), make_brain(args.model))
                else:
                    brain = make_brain(args.model)
                r = run_one(g, task, brain, args, testbed)
            finally:
                g.close()
            results.append(r)
            print(f"{'PASS' if r['passed'] else 'FAIL'} {task['id']} run {i + 1}: {r['seconds']}s, {r['turns']} turns, "
                  f"agent said {r['claimed']}" + (f" ({r['error']})" if r["error"] else ""), flush=True)

    meta = {"when": time.strftime("%Y-%m-%d %H:%M"), "watch": not args.no_watch,
            "models": "mock" if args.mock else (f"{args.fast_model} + {args.model}" if routed else args.model),
            "ghost": exe}
    write_reports(results, meta, Path(args.out))
    print(f"\n{sum(r['passed'] for r in results)}/{len(results)} passed. Report: {Path(args.out) / 'latest.md'}")
    return 0 if all(r["passed"] for r in results) else 1


if __name__ == "__main__":
    sys.exit(main())
