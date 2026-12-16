"""The live session controller: an interruptible, verified agent loop over Ghost.

The loop is: the model streams a turn, calls real Ghost tools through MCP,
every tool result goes back to the model as structured feedback, and a task
only counts as done when the model's own completion checks pass when the
controller runs them against the app. The human can steer or stop at any time.
"""
from __future__ import annotations

import json
import queue
import threading
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field
from typing import Any, Protocol

from ghost_mcp import GhostMCP, ToolResult

# Tools the model sees by default: the lean desktop verbs plus browser tabs.
# Everything else Ghost advertises stays reachable with --toolset all.
CORE_TOOLS = {
    "ghost_see", "ghost_find", "ghost_act", "ghost_key", "ghost_snapshot", "ghost_scroll",
    "ghost_drag", "ghost_wait", "ghost_query", "ghost_assert", "ghost_run", "ghost_screenshot",
    "ghost_window", "ghost_shell", "ghost_clipboard", "ghost_session_state", "ghost_http_get",
    "ghost_browser_launch", "ghost_browser_attach", "ghost_browser_tabs", "ghost_tab_open",
    "ghost_tab_navigate", "ghost_tab_click", "ghost_tab_type", "ghost_tab_press", "ghost_tab_text",
    "ghost_tab_describe", "ghost_tab_find", "ghost_tab_wait_for", "ghost_tab_screenshot",
    "ghost_tab_scroll", "ghost_tab_select_option", "ghost_tab_close",
}
# The model never drives these itself: the controller owns stopping.
CONTROLLER_ONLY = {"ghost_stop", "ghost_reset", "ghost_focus_policy"}
# Tools a completion check may use: read-only predicates over real app state.
CHECK_TOOLS = {"ghost_assert", "ghost_wait", "ghost_tab_wait_for", "ghost_query", "ghost_find", "ghost_tab_find"}

FINISH_TOOL = {
    "name": "finish",
    "description": (
        "Declare the task complete. You MUST give checks: one or more read-only calls that prove "
        "the result in the app itself (ghost_assert value-equals on the field you set, ghost_wait "
        "for=element on the confirmation, ghost_tab_wait_for on the page). The controller runs "
        "them; the task is done only if every check passes. If a check fails you get the failure "
        "back and keep working."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "summary": {"type": "string", "description": "One or two sentences: what was done."},
            "checks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "tool": {"type": "string", "enum": sorted(CHECK_TOOLS)},
                        "arguments": {"type": "object"},
                    },
                    "required": ["tool", "arguments"],
                },
            },
        },
        "required": ["summary", "checks"],
    },
}
ASK_USER_TOOL = {
    "name": "ask_user",
    "description": "Ask the human one short question when the task is ambiguous or needs a fact only they have.",
    "input_schema": {
        "type": "object",
        "properties": {"question": {"type": "string"}},
        "required": ["question"],
    },
}
GIVE_UP_TOOL = {
    "name": "give_up",
    "description": "Stop working on a task that cannot be completed, with the reason.",
    "input_schema": {"type": "object", "properties": {"reason": {"type": "string"}}, "required": ["reason"]},
}

SYSTEM_PROMPT = """You operate the user's computer through Ghost, which drives apps through the OS accessibility layer in the background, without taking the user's screen or mouse.

How to work fast and correctly:
- Read before acting: ghost_see (window=...) returns named controls; mode=text is the cheapest way to read content. Use ghost_screenshot only when pixels matter (charts, canvas, images).
- Act by name and role with ghost_act, not by coordinates. Name the window once; later calls follow the anchor.
- Batch known sequences into one ghost_run flow instead of many single calls. Call independent read-only tools in parallel in one turn.
- Wait with ghost_wait for=element|value|navigate, never fixed sleeps.
- Every action returns verified. verified=false means nothing visibly changed: look again before retrying, never repeat blindly.
- Apps you launch with ghost_window op=launch start on Ghost's hidden desktop; that is expected.
- For web work prefer ghost_browser_launch plus ghost_tab_* tools.
- A tool call may be refused by the human or by an emergency stop. Respect it: do not try to route around a refusal.
- If the human sends a new instruction mid-task, it replaces your current plan from that point.
- Finish only with the finish tool and checks that prove the result in the app. Keep text replies to one short sentence per turn."""


# ---------------------------------------------------------------------------
# Model interface
# ---------------------------------------------------------------------------
@dataclass
class Turn:
    """One model turn: assistant content blocks plus timings."""

    content: list[dict]
    stop_reason: str | None
    first_token_ms: float | None
    total_ms: float
    cancelled: bool = False
    usage: dict = field(default_factory=dict)


class Brain(Protocol):
    def turn(self, system: list[dict], messages: list[dict], tools: list[dict],
             on_text: Callable[[str], None], cancel: threading.Event) -> Turn: ...


class AnthropicBrain:
    """Streams a Claude turn with prompt caching, and abandons it on cancel."""

    def __init__(self, model: str, max_tokens: int = 2048):
        import anthropic

        self.client = anthropic.Anthropic()
        self.model = model
        self.max_tokens = max_tokens

    def turn(self, system, messages, tools, on_text, cancel):
        t0 = time.perf_counter()
        first: float | None = None
        with self.client.messages.stream(
            model=self.model, max_tokens=self.max_tokens, system=system, messages=messages, tools=tools,
        ) as stream:
            for event in stream:
                if cancel.is_set():
                    return Turn([], "cancelled", first, (time.perf_counter() - t0) * 1000, cancelled=True)
                if first is None and event.type in ("content_block_start", "content_block_delta"):
                    first = (time.perf_counter() - t0) * 1000
                if event.type == "content_block_delta" and getattr(event.delta, "type", "") == "text_delta":
                    on_text(event.delta.text)
            msg = stream.get_final_message()
        content = [b.model_dump(exclude_none=True) for b in msg.content]
        usage = msg.usage.model_dump() if msg.usage else {}
        return Turn(content, msg.stop_reason, first, (time.perf_counter() - t0) * 1000, usage=usage)


class ScriptedBrain:
    """Replays canned turns; used by --mock and the tests."""

    def __init__(self, turns: Iterable[list[dict]]):
        self.turns = list(turns)
        self.seen: list[list[dict]] = []

    def turn(self, system, messages, tools, on_text, cancel):
        self.seen.append(json.loads(json.dumps(messages)))
        content = self.turns.pop(0) if self.turns else [
            {"type": "tool_use", "id": f"gu{len(self.seen)}", "name": "give_up", "input": {"reason": "script ended"}}
        ]
        for b in content:
            if b.get("type") == "text":
                on_text(b["text"])
        stop = "tool_use" if any(b.get("type") == "tool_use" for b in content) else "end_turn"
        return Turn(content, stop, 1.0, 1.0)


# ---------------------------------------------------------------------------
# Human channel
# ---------------------------------------------------------------------------
class Console:
    """Lines from the human arrive on a queue, so they can land mid-task.

    `/stop` (or Ctrl+C) halts Ghost immediately. Any other line typed while a
    task runs is a steering message: it cancels the model turn in progress and
    is delivered as the next instruction.
    """

    def __init__(self, out: Callable[[str], None] | None = None, read_stdin: bool = True):
        self.lines: queue.Queue[str | None] = queue.Queue()
        self.out = out or (lambda s: print(s, end="", flush=True))
        if read_stdin:
            threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self) -> None:
        import sys

        for line in sys.stdin:
            self.lines.put(line.rstrip("\n"))
        self.lines.put(None)

    def say(self, s: str) -> None:
        self.out(s)


# ---------------------------------------------------------------------------
# Approval policy
# ---------------------------------------------------------------------------
@dataclass
class Policy:
    mode: str = "ask"  # auto | ask | dry-run
    annotations: dict = field(default_factory=dict)  # tool name -> MCP annotations

    def read_only(self, name: str) -> bool:
        return bool(self.annotations.get(name, {}).get("readOnlyHint"))

    def needs_approval(self, name: str, args: dict) -> bool:
        if self.mode == "auto" or self.read_only(name):
            return False
        if self.mode == "dry-run":
            return True
        a = self.annotations.get(name, {})
        # Ask for anything that runs programs, reaches the network to change
        # something, or closes windows. Background clicks and typing in an app
        # the task named are the job itself and run without a prompt.
        if a.get("openWorldHint"):
            return True
        if name == "ghost_window" and args.get("op") == "state" and args.get("state") == "close":
            return True
        if name == "ghost_clipboard" and args.get("op") == "set":
            return False
        return False


# ---------------------------------------------------------------------------
# The controller
# ---------------------------------------------------------------------------
@dataclass
class TaskOutcome:
    status: str  # verified | unverified | gave_up | stopped | turn_limit
    summary: str
    turns: int
    seconds: float


class Session:
    def __init__(self, ghost: GhostMCP, brain: Brain, console: Console, *, policy_mode: str = "ask",
                 toolset: str = "core", max_turns: int = 40, trace_path: str | None = None,
                 allow_unverified: bool = False):
        self.ghost = ghost
        self.brain = brain
        self.console = console
        self.max_turns = max_turns
        self.allow_unverified = allow_unverified
        self.cancel = threading.Event()
        self.stopped = threading.Event()
        self.steer: queue.Queue[str] = queue.Queue()
        self.running = threading.Event()
        self.awaiting = threading.Event()
        self.answers: queue.Queue[str | None] = queue.Queue()
        self.idle_lines: queue.Queue[str | None] = queue.Queue()
        self.trace = open(trace_path, "a", encoding="utf-8") if trace_path else None

        ann = {t["name"]: t.get("annotations", {}) for t in ghost.tools}
        self.policy = Policy(mode=policy_mode, annotations=ann)
        self.tools = self._model_tools(toolset)
        self.system = [{"type": "text", "text": SYSTEM_PROMPT, "cache_control": {"type": "ephemeral"}}]
        threading.Thread(target=self._route_console, daemon=True).start()

    # -- setup -------------------------------------------------------------
    def _model_tools(self, toolset: str) -> list[dict]:
        tools = []
        for t in self.ghost.tools:
            name = t["name"]
            if name in CONTROLLER_ONLY or (toolset == "core" and name not in CORE_TOOLS):
                continue
            tools.append({
                "name": name,
                "description": t.get("description", "")[:1024],
                "input_schema": t.get("inputSchema", {"type": "object", "properties": {}}),
            })
        tools += [ASK_USER_TOOL, GIVE_UP_TOOL, dict(FINISH_TOOL)]
        tools[-1]["cache_control"] = {"type": "ephemeral"}  # cache every tool schema
        return tools

    def _log(self, kind: str, **kw: Any) -> None:
        if self.trace:
            self.trace.write(json.dumps({"t": time.time(), "kind": kind, **kw}) + "\n")
            self.trace.flush()

    # -- human input while a task runs --------------------------------------
    def _route_console(self) -> None:
        """One reader for every human line: answers, then stop/steer, then new tasks."""
        while True:
            line = self.console.lines.get()
            if self.awaiting.is_set():
                self.answers.put(line)
            elif self.running.is_set():
                if line is None:
                    self.idle_lines.put(None)  # stdin closed (batch/cron): keep working, Ctrl+C still stops
                elif line.strip().lower() in ("/stop", "stop"):
                    self.interrupt(hard=True)
                elif line.strip():
                    self.steer.put(line.strip())
                    self.cancel.set()  # abandon the stale plan now, not after the turn
                    self.console.say(f"\n[steer] {line.strip()}\n")
            else:
                self.idle_lines.put(line)
            if line is None:
                return

    def ask(self, prompt: str) -> str | None:
        self.awaiting.set()
        try:
            self.console.say(prompt)
            return self.answers.get()
        finally:
            self.awaiting.clear()

    def interrupt(self, hard: bool) -> None:
        self.cancel.set()
        if hard:
            self.stopped.set()
            self.ghost.stop()
            self.console.say("\n[stop] Ghost halted.\n")
            self._log("stop")

    # -- one tool call ------------------------------------------------------
    def _approve(self, name: str, args: dict) -> bool:
        if not self.policy.needs_approval(name, args):
            return True
        if self.policy.mode == "dry-run":
            return False
        ans = self.ask(f"\n[approve] {name} {json.dumps(args)[:300]}  allow? [y/N] ")
        return (ans or "").strip().lower() in ("y", "yes")

    def _tool_result_block(self, tool_use_id: str, r: ToolResult, keep_images: bool) -> dict:
        content: list[dict] = [{"type": "text", "text": r.text[:12000] or ("ok" if r.ok else "error")}]
        if keep_images:
            for img in r.images[:2]:
                content.append({"type": "image", "source": {"type": "base64", "media_type": img["media_type"], "data": img["data"]}})
        return {"type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": not r.ok}

    def _run_tool(self, use: dict) -> dict:
        name, args, uid = use["name"], use.get("input", {}) or {}, use["id"]
        if self.stopped.is_set() or self.cancel.is_set():
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True,
                    "content": [{"type": "text", "text": "skipped: the human interrupted before this ran"}]}
        if not self._approve(name, args):
            why = "dry-run: not executed" if self.policy.mode == "dry-run" else "refused by the human"
            self.console.say(f"  [{name}] {why}\n")
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True, "content": [{"type": "text", "text": why}]}
        t0 = time.perf_counter()
        try:
            r = self.ghost.call(name, args)
        except Exception as e:  # transport failure: report it to the model
            r = ToolResult(name=name, ok=False, text=f"call failed: {e}")
        ms = (time.perf_counter() - t0) * 1000
        flag = "" if r.verified is None else (" verified" if r.verified else " NOT verified")
        self.console.say(f"  [{name}] {'ok' if r.ok else 'error'}{flag} {ms:.0f}ms\n")
        self._log("tool", name=name, args=args, ok=r.ok, verified=r.verified, ms=round(ms, 1))
        return self._tool_result_block(uid, r, keep_images=True)

    def _run_checks(self, checks: list[dict]) -> tuple[bool, list[str]]:
        notes: list[str] = []
        if not checks:
            return False, ["no checks given: name at least one read-only check that proves the result"]
        passed = True
        for c in checks:
            tool, args = c.get("tool"), c.get("arguments", {}) or {}
            if tool not in CHECK_TOOLS:
                passed = False
                notes.append(f"{tool}: not an allowed check tool")
                continue
            try:
                r = self.ghost.call(tool, args)
            except Exception as e:
                r = ToolResult(name=tool, ok=False, text=str(e))
            ok = r.ok and _check_passed(r)
            passed &= ok
            notes.append(f"{tool} {json.dumps(args)[:200]}: {'PASS' if ok else 'FAIL'} {r.text[:300]}")
        return passed, notes

    # -- the task loop ------------------------------------------------------
    def _context_note(self) -> str:
        """Cheap grounding for turn one: where the human is and what is open."""
        parts = []
        for name, args in (("ghost_session_state", {}), ("ghost_window", {"op": "list"})):
            try:
                r = self.ghost.call(name, args, timeout=15)
                parts.append(f"{name}: {r.text[:4000]}")
            except Exception as e:
                parts.append(f"{name}: unavailable ({e})")
        return "\n".join(parts)

    def run_task(self, task: str) -> TaskOutcome:
        t_start = time.perf_counter()
        self.cancel.clear()
        self.stopped.clear()
        while not self.steer.empty():
            self.steer.get_nowait()
        try:  # lift a stop this controller raised last time; a human stop stays
            self.ghost.call("ghost_reset", {"scope": "process"}, timeout=10)
        except Exception:
            pass

        messages: list[dict] = [{"role": "user", "content": [
            {"type": "text", "text": f"TASK: {task}\n\nCurrent desktop:\n{self._context_note()}"}]}]
        self._log("task_start", task=task)
        self.running.set()
        try:
            for turn_no in range(1, self.max_turns + 1):
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", turn_no, t_start)
                _prune_images(messages)
                turn = self.brain.turn(self.system, messages, self.tools, self.console.say, self.cancel)
                self._log("model", turn=turn_no, first_token_ms=turn.first_token_ms, ms=round(turn.total_ms, 1),
                          cancelled=turn.cancelled, usage=turn.usage)
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", turn_no, t_start)
                if turn.cancelled:
                    # Steering arrived mid-stream: drop the stale turn, deliver the new instruction.
                    messages.append({"role": "user", "content": [{"type": "text", "text": self._drain_steer()}]})
                    _merge_user_turns(messages)
                    self.cancel.clear()
                    continue

                messages.append({"role": "assistant", "content": turn.content})
                uses = [b for b in turn.content if b.get("type") == "tool_use"]
                if not uses:
                    nudge = self._drain_steer() or "Continue. Call tools to make progress, or finish with checks."
                    messages.append({"role": "user", "content": [{"type": "text", "text": nudge}]})
                    continue

                results: list[dict] = []
                outcome: TaskOutcome | None = None
                for use in uses:
                    name = use["name"]
                    if name == "finish":
                        if self.cancel.is_set():
                            results.append(_skip(use["id"]))
                            continue
                        ok, notes = self._run_checks(use["input"].get("checks", []))
                        summary = use["input"].get("summary", "")
                        self._log("finish", ok=ok, notes=notes)
                        if ok or self.allow_unverified:
                            self.console.say(f"\n[done{' (verified)' if ok else ' (UNVERIFIED)'}] {summary}\n")
                            for n in notes:
                                self.console.say(f"   {n[:160]}\n")
                            outcome = self._outcome("verified" if ok else "unverified", summary, turn_no, t_start)
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "is_error": not ok,
                                        "content": [{"type": "text", "text": "\n".join(notes) +
                                                     ("" if ok else "\nNot done: a check failed. Fix it and finish again.")}]})
                    elif name == "give_up":
                        reason = use["input"].get("reason", "")
                        self.console.say(f"\n[gave up] {reason}\n")
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "content": "acknowledged"})
                        outcome = self._outcome("gave_up", reason, turn_no, t_start)
                    elif name == "ask_user":
                        ans = self.ask(f"\n[question] {use['input'].get('question', '')}\n> ")
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "content": ans or "(no answer)"})
                    else:
                        results.append(self._run_tool(use))
                if outcome:
                    return outcome
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", turn_no, t_start)
                user_content: list[dict] = list(results)
                steer = self._drain_steer()
                if steer:
                    user_content.append({"type": "text", "text": steer})
                    self.cancel.clear()
                messages.append({"role": "user", "content": user_content})
            return self._outcome("turn_limit", f"hit {self.max_turns} turns", self.max_turns, t_start)
        finally:
            self.running.clear()

    def _drain_steer(self) -> str:
        items = []
        while not self.steer.empty():
            items.append(self.steer.get_nowait())
        if not items:
            return ""
        return "NEW INSTRUCTION FROM THE HUMAN (replaces your plan from here): " + " / ".join(items)

    def _outcome(self, status: str, summary: str, turns: int, t_start: float) -> TaskOutcome:
        o = TaskOutcome(status, summary, turns, round(time.perf_counter() - t_start, 2))
        self._log("task_end", status=status, summary=summary, turns=turns, seconds=o.seconds)
        return o


# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------
def _skip(uid: str) -> dict:
    return {"type": "tool_result", "tool_use_id": uid, "is_error": True,
            "content": [{"type": "text", "text": "skipped: the human interrupted"}]}


def _check_passed(r: ToolResult) -> bool:
    d = r.data
    if not isinstance(d, dict):
        return r.ok
    if d.get("timed_out") or d.get("ok") is False or d.get("passed") is False or d.get("found") is False:
        return False
    if d.get("unmatched"):  # ghost_query left a field unread
        return False
    return True


def _prune_images(messages: list[dict], keep_last: int = 1) -> None:
    """Keep only the newest screenshot(s) in context; older pixels are stale and slow."""
    seen = 0
    for msg in reversed(messages):
        if msg["role"] != "user" or not isinstance(msg["content"], list):
            continue
        for block in msg["content"]:
            if block.get("type") != "tool_result" or not isinstance(block.get("content"), list):
                continue
            imgs = [c for c in block["content"] if c.get("type") == "image"]
            if not imgs:
                continue
            seen += 1
            if seen > keep_last:
                block["content"] = [c for c in block["content"] if c.get("type") != "image"] + [
                    {"type": "text", "text": "(older screenshot removed)"}]


def _merge_user_turns(messages: list[dict]) -> None:
    """Two user messages in a row (after a dropped turn) become one."""
    if len(messages) >= 2 and messages[-1]["role"] == messages[-2]["role"] == "user":
        last = messages.pop()
        messages[-1]["content"] = list(messages[-1]["content"]) + list(last["content"])
