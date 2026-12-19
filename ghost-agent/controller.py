"""The live session controller: an interruptible, verified agent loop over Ghost.

The loop is: the model streams a turn, calls real Ghost tools through MCP,
every tool result goes back to the model as structured feedback, and a task
only counts as done when the model's own completion checks pass when the
controller runs them against the app. The human can steer or stop at any time.
"""
from __future__ import annotations

import json
import queue
import sys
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
# Desktop apps only, for small and local models: every extra schema costs
# them prompt time and, worse, gives them a wrong tool to reach for (a 3B
# model asked to type into a GTK form reached for the browser-tab tools).
LEAN_TOOLS = {
    "ghost_see", "ghost_find", "ghost_act", "ghost_key", "ghost_scroll", "ghost_wait", "ghost_assert",
    "ghost_window", "ghost_screenshot",
}
# The model never drives these itself: the controller owns stopping.
CONTROLLER_ONLY = {"ghost_stop", "ghost_reset", "ghost_focus_policy"}
# Tools a completion check may use: read-only predicates over real app state.
CHECK_TOOLS = {"ghost_assert", "ghost_wait", "ghost_tab_wait_for", "ghost_query", "ghost_find", "ghost_tab_find"}

# Acting desktop verbs whose effect is read back as a UI delta after they run.
WATCH_TOOLS = {"ghost_act", "ghost_key", "ghost_scroll", "ghost_drag", "ghost_run"}

# Guide mode ("Show me"): Ghost teaches instead of doing. The model may only
# look, wait for the human, check, and point. Nothing that changes the app runs.
GUIDE_TOOLS = {
    "ghost_see", "ghost_find", "ghost_snapshot", "ghost_screenshot", "ghost_query", "ghost_assert",
    "ghost_wait", "ghost_session_state", "ghost_tab_text", "ghost_tab_describe", "ghost_tab_find",
    "ghost_tab_wait_for", "ghost_tab_screenshot",
}

POINT_TOOL = {
    "name": "point_at",
    "description": (
        "Show the human where something is: draws a ring around a control on their screen with a short "
        "label, and shows the same step in the control panel. Give the window and the control's name "
        "(and role if names repeat). Use it to teach, to confirm which control you mean before a risky "
        "step, or when the human asks where something is. Labels are one short instruction, like "
        "'Click Save'."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "window": {"type": "string"},
            "name": {"type": "string", "description": "The control's accessible name"},
            "role": {"type": "string"},
            "label": {"type": "string", "description": "What to tell the human, under ten words"},
        },
        "required": ["name", "label"],
    },
}

GUIDE_NOTE = """GUIDE MODE: the human wants to learn how to do this themselves. Do not operate the app; action tools are not available. Teach one step at a time:
1. Find the control (ghost_see / ghost_find), then point_at it with a short instruction.
2. Wait for the human to do it: ghost_wait for=value or for=element with a generous timeout_ms (60000), or look again with ghost_see.
3. When the change shows up, move to the next step. If it does not, point again and say what to look for.
Finish with checks that prove the human got the result, exactly as when you do the work yourself."""

SPEEDS = ("fast", "careful")
MODES = ("do", "guide")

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
- Every action returns verified, and usually changes: what appeared, disappeared or changed in the window because of it. Read changes before deciding whether you need ghost_see again. verified=false means nothing visibly changed: look again before retrying, never repeat blindly.
{launch_note}
- For web work prefer ghost_browser_launch plus ghost_tab_* tools.
- A tool call may be refused by the human or by an emergency stop. Respect it: do not try to route around a refusal.
- If the human sends a new instruction mid-task, it replaces your current plan from that point.
- Finish only with the finish tool and checks that prove the result in the app. Keep text replies to one short sentence per turn."""

LAUNCH_NOTE = "- Apps you launch with ghost_window op=launch start on Ghost's hidden desktop; that is expected."
# What differs on a Mac, from what Ghost's macOS engine does today (see docs/macos-report.md).
MAC_NOTE = """THIS COMPUTER IS A MAC (macOS):
- Shortcuts use Cmd, not Ctrl: ghost_key keys="Cmd+C", "Cmd+V", "Cmd+S", "Cmd+W", "Cmd+Q", "Cmd+Tab", "Cmd+Space". Ctrl+C in a terminal is still Ctrl+C.
- Apps you launch open on the human's screen; there is no hidden desktop on macOS.
- Prefer ghost_see and ghost_act (Accessibility: AXPress, AXValue). They are the paths verified on a real Mac. Keyboard and mouse events are implemented but less proven, so read their result.
- There is no OCR and no per-window screenshot on macOS yet; ghost_screenshot captures the display.
- Some apps (Electron, SwiftUI, games) expose few controls. If ghost_see shows little, say so instead of guessing coordinates."""


LINUX_NOTE = """On Linux:
- A text box often shares its name with the label beside it, and the label comes first. To type, pass role="edit" and index=0 with the name: ghost_act {"window": ..., "name": "<label>", "role": "edit", "index": 0, "action": "type", "text_input": ...}. Without the index the name alone picks the label. Check it the same way: ghost_assert with name and role="edit".
- Typing writes the text through the accessibility layer. If an error says focus could not be confirmed, the call matched something that is not a text box; it is not a reason to focus the window."""

LEAN_NOTE = """Exact call shapes (copy them):
- Type into a field: ghost_act {"window": "<window title>", "name": "<the field's label>", "role": "edit", "index": 0, "action": "type", "text_input": "<what to type>"}. The text to type goes in text_input, never in name. Keep role and index: a label with the same name often comes before the box.
- Click a button: ghost_act {"window": "<window title>", "name": "<button label>", "action": "click"}
- Finish with a check that reads the value back: finish {"summary": "...", "checks": [{"tool": "ghost_assert", "arguments": {"window": "<window title>", "predicate": "value-equals", "name": "<the field's label>", "role": "edit", "text": "<what you typed>"}}]}
What you typed sits inside the box, so ghost_find and ghost_wait for text will not see it. Once ghost_act type returns ok, call finish with the check above.
If a call fails, read its error and change the arguments; do not repeat the same call."""


NUDGE = ("Reply with a tool call, not text. If the task is not done, call the next tool. "
         "If it is done, call the finish tool now with checks that read the result back.")


def system_prompt(platform: str = sys.platform) -> str:
    if platform == "darwin":
        return SYSTEM_PROMPT.replace("{launch_note}\n", "") + "\n\n" + MAC_NOTE
    prompt = SYSTEM_PROMPT.replace("{launch_note}", LAUNCH_NOTE)
    if platform.startswith("linux"):
        prompt += "\n\n" + LINUX_NOTE
    return prompt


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
    model: str = ""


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
        return Turn(content, msg.stop_reason, first, (time.perf_counter() - t0) * 1000, usage=usage, model=self.model)


class RoutedBrain:
    """A fast model for routine turns, a strong one when it matters.

    The strong model plans the first turn of every task and takes over for a
    few turns after anything goes wrong: a tool error, an action that did not
    verify, a failed completion check, or a new instruction from the human.
    Most turns of a working task are "read the result, take the obvious next
    step", which the fast model does at a fraction of the latency.
    """

    def __init__(self, fast: Brain, strong: Brain, boost_turns: int = 2):
        self.fast, self.strong, self.boost_turns = fast, strong, boost_turns
        self.boost = 0
        self.careful = False  # "Careful" speed: the strong model takes every turn

    def new_task(self) -> None:
        self.boost = 1

    def escalate(self) -> None:
        self.boost = max(self.boost, self.boost_turns)

    def turn(self, system, messages, tools, on_text, cancel):
        brain = self.strong if (self.careful or self.boost > 0) else self.fast
        self.boost = max(0, self.boost - 1)
        return brain.turn(system, messages, tools, on_text, cancel)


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
                 allow_unverified: bool = False, watch: bool = True, overlay: Any = None,
                 mode: str = "do", speed: str = "fast", instructions: str = "",
                 recipes: Any = None, replay: bool = True, memory_tasks: int = 6,
                 platform: str = sys.platform):
        self.ghost = ghost
        self.brain = brain
        self.console = console
        self.max_turns = max_turns
        self.allow_unverified = allow_unverified
        self.watch = watch
        self.listeners: list[Callable[[str, dict], None]] = []
        self._seqs: dict[str, int] = {}  # window -> last ghost_see delta seq
        self._last_window: str | None = None
        self._weak_ok = False
        self.state = "idle"  # idle | working | approval | question | stopped
        self.unpaused = threading.Event()
        self.unpaused.set()
        self.cancel = threading.Event()
        self.stopped = threading.Event()
        self.steer: queue.Queue[str] = queue.Queue()
        self.running = threading.Event()
        self._acting, self._acted_at = 0, 0.0  # Ghost's own input in flight (for the Linux stop key)
        self.awaiting = threading.Event()
        self.answers: queue.Queue[str | None] = queue.Queue()
        self.idle_lines: queue.Queue[str | None] = queue.Queue()
        self.trace = open(trace_path, "a", encoding="utf-8") if trace_path else None
        self.overlay = overlay  # draws point_at rings on the real screen, when available
        self.toolset = toolset
        self.mode, self.speed, self.instructions = "do", "fast", ""
        self._active_mode = "do"
        self.platform = platform  # the prompt says Cmd, not Ctrl, on a Mac
        self.recipes, self.replay = recipes, replay  # verified tasks replayed without the model
        self.history: list[dict] = []  # earlier tasks this session, for follow-ups
        self.memory_tasks = memory_tasks
        self._task = ""
        self._steps: list[dict] = []  # actions that worked this task, in order
        self._steered = False

        ann = {t["name"]: t.get("annotations", {}) for t in ghost.tools}
        self.policy = Policy(mode=policy_mode, annotations=ann)
        self.configure(mode=mode, speed=speed, instructions=instructions)
        self.tools = self._model_tools(toolset)
        self._build_system()
        threading.Thread(target=self._route_console, daemon=True).start()

    # -- setup -------------------------------------------------------------
    def configure(self, *, mode: str | None = None, speed: str | None = None,
                  instructions: str | None = None) -> dict:
        """Change settings. They take effect at the start of the next task, never mid-task."""
        if mode is not None:
            if mode not in MODES:
                raise ValueError(f"mode must be one of {MODES}")
            self.mode = mode
        if speed is not None:
            if speed not in SPEEDS:
                raise ValueError(f"speed must be one of {SPEEDS}")
            self.speed = speed
        if instructions is not None:
            self.instructions = instructions.strip()[:4000]
        out = self.settings()
        self._log("settings", **out)
        return out

    def settings(self) -> dict:
        return {"mode": self.mode, "speed": self.speed, "instructions": self.instructions}

    def _build_system(self) -> None:
        blocks = [{"type": "text", "text": system_prompt(self.platform)}]
        if self.toolset == "lean":  # small models: spell out the shapes they most often get wrong
            blocks.append({"type": "text", "text": LEAN_NOTE})
        if self._active_mode == "guide":
            blocks.append({"type": "text", "text": GUIDE_NOTE})
        if self.instructions:
            blocks.append({"type": "text", "text": "The human's standing instructions (follow them unless the task "
                                                   "says otherwise):\n" + self.instructions})
        blocks[-1]["cache_control"] = {"type": "ephemeral"}
        self.system = blocks

    def _apply_settings(self) -> None:
        self._active_mode = self.mode
        if hasattr(self.brain, "careful"):
            self.brain.careful = self.speed == "careful"
        self.tools = self._model_tools(self.toolset)
        self._build_system()

    def _model_tools(self, toolset: str) -> list[dict]:
        tools = []
        guide = self._active_mode == "guide"
        for t in self.ghost.tools:
            name = t["name"]
            if name in CONTROLLER_ONLY or (toolset == "core" and name not in CORE_TOOLS) \
                    or (toolset == "lean" and name not in LEAN_TOOLS):
                continue
            if guide and name not in GUIDE_TOOLS:
                continue
            tools.append({
                "name": name,
                "description": t.get("description", "")[:1024],
                "input_schema": t.get("inputSchema", {"type": "object", "properties": {}}),
            })
        if any(t["name"] == "ghost_find" for t in self.ghost.tools):
            tools.append(POINT_TOOL)
        tools += [ASK_USER_TOOL, GIVE_UP_TOOL, dict(FINISH_TOOL)]
        tools[-1]["cache_control"] = {"type": "ephemeral"}  # cache every tool schema
        return tools

    def _log(self, kind: str, **kw: Any) -> None:
        """Every event goes to the trace file and to listeners (the control panel)."""
        row = {"t": time.time(), "kind": kind, **kw}
        if self.trace:
            self.trace.write(json.dumps(row) + "\n")
            self.trace.flush()
        for fn in list(self.listeners):
            try:
                fn(kind, row)
            except Exception:  # a broken listener must never break the task
                self.listeners.remove(fn)

    def _set_state(self, state: str) -> None:
        self.state = state
        self._log("state", state=state)

    def _text(self, delta: str) -> None:
        self.console.say(delta)
        self._log("text", delta=delta)

    def _escalate(self, reason: str) -> None:
        if hasattr(self.brain, "escalate"):
            self.brain.escalate()
            self._log("escalate", reason=reason)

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
                    self.redirect(line.strip())
            else:
                self.idle_lines.put(line)
            if line is None:
                return

    def redirect(self, text: str, source: str = "typed") -> None:
        """A new instruction mid-task: drop the stale plan now, not after the turn."""
        self.steer.put(text)
        if source == "voice":
            self._task = text  # the finished sentence is the task (memory and recipes use it)
        else:
            self._steered = True
        self.cancel.set()
        self.console.say(f"\n[steer] {text}\n")
        self._log("steer", text=text, source=source)

    def ask(self, prompt: str, kind: str = "question", **detail: Any) -> str | None:
        self.awaiting.set()
        self._set_state(kind)
        self._log("ask", ask=kind, prompt=prompt.strip(), **detail)
        try:
            self.console.say(prompt)
            return self.answers.get()
        finally:
            self.awaiting.clear()
            if self.running.is_set():
                self._set_state("working")

    def pause(self) -> None:
        """The human started talking: hold the next action until they finish."""
        self.unpaused.clear()
        self._log("pause")

    def resume(self) -> None:
        if not self.unpaused.is_set():
            self.unpaused.set()
            self._log("resume")

    def ghost_is_acting(self, grace_s: float = 0.6) -> bool:
        """True while a Ghost tool call runs, and briefly after (its key events arrive late).

        Where the OS cannot mark injected keys (X11), an Esc that lands now is
        taken to be Ghost's own, so Ghost pressing Esc never stops Ghost.
        """
        return self._acting > 0 or time.monotonic() - self._acted_at < grace_s

    def interrupt(self, hard: bool) -> None:
        self.cancel.set()
        self.unpaused.set()
        if self.awaiting.is_set():
            self.answers.put("n")  # a pending approval or question is declined
        if hard:
            self.stopped.set()
            self.ghost.stop()
            self.console.say("\n[stop] Ghost halted.\n")
            self._log("stop")
            self._set_state("stopped")

    # -- one tool call ------------------------------------------------------
    def _approve(self, name: str, args: dict) -> bool:
        if not self.policy.needs_approval(name, args):
            return True
        if self.policy.mode == "dry-run":
            return False
        ans = self.ask(f"\n[approve] {name} {json.dumps(args)[:300]}  allow? [y/N] ", kind="approval",
                       tool=name, args=args)
        self._log("approval", tool=name, allowed=(ans or "").strip().lower() in ("y", "yes"))
        return (ans or "").strip().lower() in ("y", "yes")

    def _tool_result_block(self, tool_use_id: str, r: ToolResult, keep_images: bool) -> dict:
        content: list[dict] = [{"type": "text", "text": r.text[:12000] or ("ok" if r.ok else "error")}]
        if keep_images:
            for img in r.images[:2]:
                content.append({"type": "image", "source": {"type": "base64", "media_type": img["media_type"], "data": img["data"]}})
        return {"type": "tool_result", "tool_use_id": tool_use_id, "content": content, "is_error": not r.ok}

    def _run_tool(self, use: dict) -> dict:
        name, args, uid = use["name"], use.get("input", {}) or {}, use["id"]
        args = _normalize_args(name, args, self._props(name), self.platform)
        if "_unparsed_arguments" in args:  # broken JSON from the model: never guess what it meant
            self._log("tool", id=uid, name=name, args=args, ok=False, verified=None, ms=0,
                      error="arguments were not valid JSON", changes=None)
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True, "content": [{"type": "text", "text":
                    "not run: the arguments were not valid JSON. Call the tool again with a complete JSON object."}]}
        if not self.policy.read_only(name):
            self.unpaused.wait(timeout=30)  # push-to-talk holds actions (looking goes on), never forever
        if self.stopped.is_set() or self.cancel.is_set():
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True,
                    "content": [{"type": "text", "text": "skipped: the human interrupted before this ran"}]}
        if self._active_mode == "guide" and name not in GUIDE_TOOLS:
            self._log("tool", id=uid, name=name, args=args, ok=False, verified=None, ms=0,
                      error="guide mode: Ghost only shows the way", changes=None)
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True, "content": [{"type": "text", "text":
                    "refused: guide mode. Do not operate the app. point_at the control and let the human do it."}]}
        if not self._approve(name, args):
            why = "dry-run: not executed" if self.policy.mode == "dry-run" else "refused by the human"
            self.console.say(f"  [{name}] {why}\n")
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True, "content": [{"type": "text", "text": why}]}
        window = args.get("window") if isinstance(args.get("window"), str) else None
        if window:
            self._last_window = window
        watching = self.watch and name in WATCH_TOOLS
        if watching:
            self._baseline(window or self._last_window)
        self._log("tool_start", id=uid, name=name, args=args)
        t0 = time.perf_counter()
        self._acting += 1
        try:
            r = self.ghost.call(name, args)
        except Exception as e:  # transport failure: report it to the model
            r = ToolResult(name=name, ok=False, text=f"call failed: {e}")
        finally:
            self._acting -= 1
            self._acted_at = time.monotonic()
        ms = (time.perf_counter() - t0) * 1000
        changes = self._changes(window or self._last_window) if watching and r.ok else None
        if changes is not None and isinstance(r.data, dict):
            r.data["changes"] = changes
            r.text = json.dumps(r.data, separators=(",", ":"))
        flag = "" if r.verified is None else (" verified" if r.verified else " NOT verified")
        self.console.say(f"  [{name}] {'ok' if r.ok else 'error'}{flag} {ms:.0f}ms\n")
        self._log("tool", id=uid, name=name, args=args, ok=r.ok, verified=r.verified, ms=round(ms, 1),
                  error=None if r.ok else r.text[:300], changes=_count(changes))
        if r.ok and (not self.policy.read_only(name) or name in ("ghost_wait", "ghost_tab_wait_for")):
            self._steps.append({"name": name, "args": args})
        if not r.ok:
            self._escalate(f"{name} failed")
        elif r.verified is False:
            self._escalate(f"{name} did not verify")
        return self._tool_result_block(uid, r, keep_images=True)

    def _point(self, use: dict) -> dict:
        args, uid = use.get("input", {}) or {}, use["id"]
        window = args.get("window") or self._last_window
        label = str(args.get("label", ""))[:80]
        find = {k: v for k, v in (("window", window), ("name", args.get("name")), ("role", args.get("role"))) if v}
        self._log("tool_start", id=uid, name="point_at", args=args)
        t0 = time.perf_counter()
        try:
            r = self.ghost.call("ghost_find", find, timeout=15)
        except Exception as e:
            r = ToolResult(name="ghost_find", ok=False, text=f"call failed: {e}")
        rect = _rect(r.data) if r.ok else None
        coords = r.data.get("coords", "screen") if isinstance(r.data, dict) else "screen"
        drawn = False
        if rect and self.overlay is not None and coords != "viewport":
            try:
                drawn = bool(self.overlay.show(rect, label))
            except Exception:
                drawn = False
        ms = (time.perf_counter() - t0) * 1000
        self._log("point", id=uid, window=window, name=args.get("name"), label=label, rect=rect, drawn=drawn)
        self._log("tool", id=uid, name="point_at", args=args, ok=bool(rect), verified=None, ms=round(ms, 1),
                  error=None if rect else (r.text[:300] or "control not found"), changes=None)
        if not rect:
            return {"type": "tool_result", "tool_use_id": uid, "is_error": True,
                    "content": [{"type": "text", "text": f"could not find that control: {r.text[:500]}"}]}
        where = "ring drawn on screen and shown in the panel" if drawn else "shown in the panel (no screen overlay here)"
        return {"type": "tool_result", "tool_use_id": uid,
                "content": [{"type": "text", "text": json.dumps({"ok": True, "rect": rect, "shown": where})}]}

    # -- live perception -----------------------------------------------------
    def _baseline(self, window: str | None) -> None:
        """First action on a window: take a delta baseline so changes can be diffed."""
        key = window or ""
        if key in self._seqs:
            return
        try:
            r = self.ghost.call("ghost_see", {"mode": "delta", **({"window": window} if window else {})}, timeout=10)
            if r.ok and isinstance(r.data, dict) and "seq" in r.data:
                self._seqs[key] = r.data["seq"]
        except Exception:
            pass

    def _changes(self, window: str | None) -> dict | None:
        """What changed in the window because of the action, attached to its result.

        The model sees the effect of every action in the same turn, instead of
        spending a turn and a round trip on ghost_see to find out.
        """
        key = window or ""
        if key not in self._seqs:
            return None
        args: dict = {"mode": "delta", "since_seq": self._seqs[key]}
        if window:
            args["window"] = window
        try:
            r = self.ghost.call("ghost_see", args, timeout=10)
        except Exception:
            return None
        if not (r.ok and isinstance(r.data, dict)):
            return None
        d = r.data
        if "seq" in d:
            self._seqs[key] = d["seq"]
        out = {}
        for k in ("added", "removed", "updated"):
            items = d.get(k) or []
            if items:
                out[k] = [_slim(e) for e in items[:15]] + ([f"+{len(items) - 15} more"] if len(items) > 15 else [])
        return out

    def _props(self, name: str) -> dict:
        for t in getattr(self.ghost, "tools", None) or []:
            if t.get("name") == name:
                return (t.get("inputSchema") or {}).get("properties") or {}
        return {}

    def _run_checks(self, checks: list[dict]) -> tuple[bool, list[str]]:
        notes: list[str] = []
        if not checks:
            return False, ["no checks given: name at least one read-only check that proves the result"]
        if all(_existence_only(c) for c in checks) and not self._weak_ok:
            # "The Save button exists" passes whether or not anything happened.
            self._weak_ok = True
            return False, ["every check only tests that an element exists, which is often true before the task too. "
                           "Add a check on the value or text you changed (ghost_assert value-equals / text-present, "
                           "ghost_wait for=value). If existence really is the result (a new dialog, a caption that "
                           "changed), finish again with the same checks."]
        passed = True
        for c in checks:
            tool, args = c.get("tool"), c.get("arguments", {}) or {}
            args = _normalize_args(tool, args, self._props(tool), self.platform)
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
        if not passed:
            self._escalate("completion check failed")
        return passed, notes

    # -- the task loop ------------------------------------------------------
    def _memory_note(self) -> str:
        """Earlier tasks this session, so "now do the same for INV-2042" has a referent."""
        if not self.history:
            return ""
        rows = [f"- {h['task']} -> {h['status']}: {h['summary']}" + (f" (window: {h['window']})" if h.get("window") else "")
                for h in self.history[-self.memory_tasks:]]
        return "Earlier in this session (most recent last). Use it to resolve follow-ups like \"do the same for\" " \
               "or \"undo that\"; the app may have changed since:\n" + "\n".join(rows)

    def _replay(self, task: str, rec: dict) -> tuple[bool, str]:
        """Run a saved recipe without the model. Returns (verified, note for the model if not)."""
        steps = rec["steps"]
        adapted = rec.get("adapted") or {}
        self._log("replay_start", steps=len(steps), seconds_before=rec.get("seconds"), replays=rec.get("replays", 0),
                  adapted=adapted, source=rec.get("source") if adapted else None)
        swap = ", ".join(f"{n} for {o}" for o, n in adapted.items())
        self.console.say(f"\n[replay] {len(steps)} steps that worked last time" + (f", with {swap}" if swap else "") + "\n")
        how = f" (adapted from \"{rec.get('source')}\", with {swap})" if swap else ""
        for i, st in enumerate(steps, 1):
            res = self._run_tool({"id": f"rp{i}", "name": st["name"], "input": dict(st.get("args") or {})})
            if self.stopped.is_set():
                self._log("replay_end", ok=False, reason="stopped")
                return False, ""
            if res.get("is_error"):
                why = res["content"][0]["text"][:400] if res.get("content") else "error"
                if self.cancel.is_set():
                    self._log("replay_end", ok=False, reason="redirected", at=i)
                    return False, f"Ghost had started replaying the {len(steps)} steps that worked for this task " \
                                  f"before and was interrupted after step {i - 1}. Look at the app before acting."
                self._log("replay_end", ok=False, reason="step failed", at=i)
                return False, f"Ghost replayed the steps that worked for this task last time{how}; step {i} " \
                              f"({st['name']} {json.dumps(st.get('args'))[:200]}) failed: {why}. Steps before it ran. " \
                              "The app may be partly done: look before acting, then finish the task."
        self._weak_ok = True  # these checks already proved this task once
        ok, notes = self._run_checks(rec["checks"])
        self._weak_ok = False
        if ok:
            summary = rec.get("summary") or "Done the same way as last time."
            self._log("finish", ok=True, notes=notes, summary=summary, replayed=True)
            self._log("replay_end", ok=True)
            self.console.say(f"\n[done (verified, replayed)] {summary}\n")
            if self.recipes:
                self.recipes.bump(rec.get("source") or task)
            return True, summary
        self._log("replay_end", ok=False, reason="checks failed")
        return False, f"Ghost replayed every step that worked for this task last time{how}, but the checks did not pass:\n" \
                      + "\n".join(notes) + "\nLook at the app and finish the task."

    def _context_note(self) -> str:
        """Cheap grounding for turn one: where the human is and what is open."""
        parts = []
        offered = {t.get("name") for t in self.ghost.tools}
        for name, args in (("ghost_session_state", {}), ("ghost_window", {"op": "list"})):
            if offered and name not in offered:  # e.g. Linux has no ghost_session_state
                continue
            try:
                r = self.ghost.call(name, args, timeout=15)
                parts.append(f"{name}: {r.text[:4000]}")
            except Exception as e:
                parts.append(f"{name}: unavailable ({e})")
        return "\n".join(parts)

    def run_task(self, task: str) -> TaskOutcome:
        t_start = time.perf_counter()
        self._apply_settings()
        self.cancel.clear()
        self.stopped.clear()
        self._seqs.clear()
        self._last_window = None
        self._weak_ok = False
        self._task, self._steps, self._steered = task, [], False
        if hasattr(self.brain, "new_task"):
            self.brain.new_task()
        while not self.steer.empty():
            self.steer.get_nowait()
        try:  # lift a stop this controller raised last time; a human stop stays
            self.ghost.call("ghost_reset", {"scope": "process"}, timeout=10)
        except Exception:
            pass

        memory = self._memory_note()
        self._log("task_start", task=task, mode=self._active_mode, speed=self.speed)
        self.running.set()
        self._set_state("working")
        try:
            replay_note = ""
            rec = self.recipes.get(task) if (self.recipes is not None and self.replay and self._active_mode == "do") else None
            if rec:
                done, replay_note = self._replay(task, rec)
                if done:
                    return self._outcome("verified", replay_note, 0, t_start, replayed=True)
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", 0, t_start)
                self.cancel.clear()
                replay_note = "\n\n" + replay_note if replay_note else ""
            first = f"TASK: {task}{replay_note}\n\n" + (memory + "\n\n" if memory else "") + \
                    f"Current desktop:\n{self._context_note()}"
            steer = self._drain_steer()
            messages: list[dict] = [{"role": "user", "content": [{"type": "text", "text": first + ("\n\n" + steer if steer else "")}]}]
            for turn_no in range(1, self.max_turns + 1):
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", turn_no, t_start)
                _prune_images(messages)
                turn = self.brain.turn(self.system, messages, self.tools, self._text, self.cancel)
                self._log("model", turn=turn_no, model=turn.model, first_token_ms=turn.first_token_ms,
                          ms=round(turn.total_ms, 1), cancelled=turn.cancelled, usage=turn.usage,
                          tool_calls=sum(1 for b in turn.content if b.get("type") == "tool_use"))
                if self.stopped.is_set():
                    return self._outcome("stopped", "halted by the human", turn_no, t_start)
                if turn.cancelled:
                    # Steering arrived mid-stream: drop the stale turn, deliver the new instruction.
                    self._escalate("new instruction")
                    messages.append({"role": "user", "content": [{"type": "text", "text": self._drain_steer()}]})
                    _merge_user_turns(messages)
                    self.cancel.clear()
                    continue

                messages.append({"role": "assistant", "content": turn.content})
                uses = [b for b in turn.content if b.get("type") == "tool_use"]
                if not uses:
                    nudge = self._drain_steer() or NUDGE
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
                        self._log("finish", ok=ok, notes=notes, summary=summary)
                        if ok or self.allow_unverified:
                            self.console.say(f"\n[done{' (verified)' if ok else ' (UNVERIFIED)'}] {summary}\n")
                            for n in notes:
                                self.console.say(f"   {n[:160]}\n")
                            if ok:
                                self._save_recipe(use["input"].get("checks", []), summary, t_start)
                            outcome = self._outcome("verified" if ok else "unverified", summary, turn_no, t_start)
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "is_error": not ok,
                                        "content": [{"type": "text", "text": "\n".join(notes) +
                                                     ("" if ok else "\nNot done: a check failed. Fix it and finish again.")}]})
                    elif name == "give_up":
                        reason = use["input"].get("reason", "")
                        self.console.say(f"\n[gave up] {reason}\n")
                        self._log("give_up", reason=reason)
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "content": "acknowledged"})
                        outcome = self._outcome("gave_up", reason, turn_no, t_start)
                    elif name == "ask_user":
                        ans = self.ask(f"\n[question] {use['input'].get('question', '')}\n> ", kind="question")
                        results.append({"type": "tool_result", "tool_use_id": use["id"], "content": ans or "(no answer)"})
                    elif name == "point_at":
                        results.append(self._point(use))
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
                    self._escalate("new instruction")
                messages.append({"role": "user", "content": user_content})
            return self._outcome("turn_limit", f"hit {self.max_turns} turns", self.max_turns, t_start)
        finally:
            self.running.clear()
            if self.overlay is not None:
                try:
                    self.overlay.clear()
                except Exception:
                    pass
            if self.state != "stopped":
                self._set_state("idle")

    def _drain_steer(self) -> str:
        items = []
        while not self.steer.empty():
            items.append(self.steer.get_nowait())
        if not items:
            return ""
        return "NEW INSTRUCTION FROM THE HUMAN (replaces your plan from here): " + " / ".join(items)

    def _save_recipe(self, checks: list[dict], summary: str, t_start: float) -> None:
        if self.recipes is None or self._active_mode != "do" or self._steered or not self._steps:
            return
        rec = self.recipes.put(self._task, self._steps, checks, round(time.perf_counter() - t_start, 2), summary)
        if rec:
            self._log("recipe_saved", steps=len(rec["steps"]))

    def _outcome(self, status: str, summary: str, turns: int, t_start: float, replayed: bool = False) -> TaskOutcome:
        o = TaskOutcome(status, summary, turns, round(time.perf_counter() - t_start, 2))
        self.history.append({"task": self._task, "status": status, "summary": summary[:300], "window": self._last_window})
        self._log("task_end", status=status, summary=summary, turns=turns, seconds=o.seconds, replayed=replayed)
        return o


# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------
def _slim(e: Any) -> Any:
    if not isinstance(e, dict):
        return e
    out = {k: e[k] for k in ("role", "name") if k in e}
    if e.get("enabled") is False:
        out["enabled"] = False
    for k in ("value", "text"):
        if e.get(k):
            out[k] = str(e[k])[:120]
    return out


def _count(changes: dict | None) -> dict | None:
    if changes is None:
        return None
    return {k: len(v) for k, v in changes.items()}


def _rect(d: Any) -> list[int] | None:
    """[left, top, right, bottom] from a ghost_find result, or None."""
    if not isinstance(d, dict):
        return None
    r = d.get("rect")
    if isinstance(r, dict) and all(k in r for k in ("left", "top", "right", "bottom")):
        out = [int(r["left"]), int(r["top"]), int(r["right"]), int(r["bottom"])]
    elif isinstance(r, list) and len(r) == 4:
        out = [int(v) for v in r]
    else:
        return None
    return out if out[2] > out[0] and out[3] > out[1] else None


def _skip(uid: str) -> dict:
    return {"type": "tool_result", "tool_use_id": uid, "is_error": True,
            "content": [{"type": "text", "text": "skipped: the human interrupted"}]}


def _existence_only(c: dict) -> bool:
    a = c.get("arguments") or {}
    if c.get("tool") == "ghost_assert":
        return a.get("predicate") == "element-exists"
    if c.get("tool") in ("ghost_find", "ghost_tab_find"):
        return True
    if c.get("tool") == "ghost_wait":
        return a.get("for") == "element" and a.get("appears", True) is not False
    return False


def _normalize_args(name: str, args: dict, props: dict | None = None, platform: str = sys.platform) -> dict:
    """Fix two mistakes with one clear meaning. Anything ambiguous is passed through for the server to refuse.

    1. Small models copy the check shape into a direct call: {"tool": name, "arguments": {...}}, sometimes
       with other keys beside it. Merge the inner arguments up when the tool has no "arguments" parameter,
       "tool" (if present) names this same tool, and no key is given two different values.
    2. Linux ghost-mcp ignores role when name is given without index, so {"name": "Name", "role": "edit"}
       types into the label that shares the box's name. Adding index 0 makes it honour the role the caller
       asked for (the first element with that name and role).
    """
    if not isinstance(args, dict):
        return args
    props = props or {}
    inner = args.get("arguments")
    if isinstance(inner, dict) and "arguments" not in props and args.get("tool", name) == name:
        rest = {k: v for k, v in args.items() if k not in ("tool", "arguments")}
        if all(rest.get(k, v) == v for k, v in inner.items()):
            args = {**rest, **inner}
    if (platform.startswith("linux") and name == "ghost_act" and args.get("name") and args.get("role")
            and "index" not in args and "index" in props):
        args = {**args, "index": 0}
    return args


def _check_passed(r: ToolResult) -> bool:
    d = r.data
    if not isinstance(d, dict):
        return r.ok
    inner = d.get("data")  # the real server wraps the payload: {"ok":..., "data": {...}}
    if isinstance(inner, dict) and inner is not d and not _check_passed(ToolResult(name=r.name, ok=True, text="", data=inner)):
        return False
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
