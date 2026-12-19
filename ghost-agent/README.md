# ghost-agent

A live desktop agent on Ghost. You give it a task, it works the apps in the
background through Ghost's MCP tools, and you can redirect or stop it at any
moment. It reports a task done only when checks it names pass against the app.

This is optional. It starts `ghost-mcp` for itself and changes nothing about
it, so the classic setup (Ghost as an MCP server in Claude Desktop, Claude
Code, Cursor and so on) keeps working side by side.

```sh
pip install -r requirements.txt
pip install faster-whisper         # optional: local push-to-talk
export ANTHROPIC_API_KEY=...
python agent.py --ui               # control panel: live feed, stop, approvals, voice
python agent.py --ui --guide       # Show me: Ghost points at each control, you click
python agent.py                    # same session in the terminal
python agent.py --task "Approve INV-2041 in Invoice Editor"
python agent.py --tasks tasks-example.json --approve auto
```

## Choose a model

Claude is the default. Any model behind an OpenAI-compatible API works too,
picked with a prefix on `--model`:

| `--model` | Where it runs | Key |
| --- | --- | --- |
| `claude-sonnet-4-6` (default) | Anthropic | `ANTHROPIC_API_KEY` |
| `openai:gpt-5` | OpenAI | `OPENAI_API_KEY` |
| `openrouter:<vendor>/<model>` | OpenRouter | `OPENROUTER_API_KEY` |
| `ollama:qwen2.5:7b` | Ollama, on this machine | none |
| `lmstudio:<model>` | LM Studio, on this machine | none |
| `local:<model>` | llama.cpp server, vLLM, ... (`GHOST_AGENT_BASE_URL`, default `http://localhost:8080/v1`) | optional `GHOST_AGENT_API_KEY` |

With a local model nothing leaves the machine: a non-Claude `--model` uses
that model for every turn unless you also name a `--fast-model`, so a local
run never sends a turn to a cloud API. Pick a model that supports tool calls.
If it is text-only and refuses screenshots, the agent stops sending them and
works from Ghost's accessibility text. Broken tool-call JSON, common from
small models, comes back to the model as an error to correct; it is never
guessed at and run. Local models get `--toolset lean` by default: desktop
app tools only, no browser tabs, shell or flows, because every extra tool
slows a small model down and gives it a wrong one to reach for. Pass
`--toolset core` for browser work. Small local models are much weaker than Claude or GPT at
multi-step tasks, so expect more misses; the completion checks still decide
what counts as done.

What has been measured: CI runs `qwen2.5:7b` on a 4-core runner's CPU against the
real `ghost-mcp` and a real GTK form on Linux. In two of three runs, including the latest, it typed a name
into the form and finished with a passing read-back check (3 and 5 turns, about
3.5 to 4 minutes), and a separate check confirmed the value. `qwen2.5:3b` sometimes
finishes and sometimes wanders (once it clicked OK and closed the form), so that
run is informational.

On macOS, CI builds a native AppKit form (`tests/apps/GhostAgentCheck.swift`).
A scripted job types into it through real `ghost-mcp` and reads the value back,
and that job must pass. A live job runs `qwen2.5:3b`: it typed the name and
finished verified in 4 turns (about 13 minutes, because the macOS runner gives
Ollama no GPU, so prompts read at under 10 tokens a second). 7B did not finish
reading its first prompt in 40 minutes there, so it is not run. On a real Mac
with Metal, local models are far faster. The macOS live job is informational.

On a slow machine, raise `GHOST_AGENT_MODEL_TIMEOUT` (seconds per model reply,
default 600). That is one simple task per OS; it says nothing yet about harder
tasks, or about Windows with a live model.

<img src="docs/panel.png" width="440" alt="Light theme, mid-task: a collapsible Working timeline shows narration and each step in plain language with Verified or No change badges, followed by an Allow this step? card for a shell command."> <img src="docs/panel-dark.png" width="440" alt="Dark theme, after the task: the timeline collapsed to Worked for 1.6 s, the approval reduced to one line, and a Done and checked in the app result with its passing check.">

## On a Mac

Ghost's macOS engine is partial: on a real Mac it is verified for reading
controls through Accessibility, pressing and setting them, window control and
display capture. Keyboard and mouse events are implemented but less proven,
and there is no OCR or per-window screenshot yet ([macOS
status](../README.md#platform-support), [first-build report](../docs/macos-report.md)).
The agent tells the model this, along with using Cmd instead of Ctrl, so it
plays to what works.

```sh
xcode-select --install                       # compiler and linker, once
cargo build --release -p ghost-mcp           # from the repo root
cargo run --release -p ghost-cli -- doctor   # checks Accessibility and Screen Recording
cd ghost-agent
python3 -m venv .venv && . .venv/bin/activate
pip install -r requirements.txt              # includes pyobjc on a Mac
export ANTHROPIC_API_KEY=...
python agent.py --ui
```

macOS grants permissions to the app you start Ghost from (Terminal, iTerm,
your editor), not to Ghost itself. In System Settings > Privacy & Security,
allow that app:

- **Accessibility**: required. Ghost reads and operates apps through it.
- **Screen & System Audio Recording**: for screenshots.
- **Input Monitoring**: for the double-Esc stop. macOS asks the first time.
  Without it Ghost still stops from the panel, `/stop` and Ctrl+C.
- **Microphone**: asked by the browser the first time you hold to talk.

Quit and reopen that app after changing a permission. If macOS asks whether
Python may find devices on local networks, Ghost does not need it: the panel
only uses 127.0.0.1. If the panel stops loading after Don't Allow, turn Python
back on under Local Network.

The pointing ring and the stop listener run in a small helper process
(`mac_helper.py`), since macOS only draws from a main thread. The ring is a
click-through window above full-screen apps, one per display, on every Space.
The listener is listen-only and reads Escape and nothing else. Escape keys
sent by the ghost-mcp process this agent started are ignored, so Ghost never
stops itself.

## Control panel

`--ui` serves a small app on `127.0.0.1` behind a random per-run token and
opens it as an Edge, Chrome or Brave app window (a Safari tab on a Mac
without one). It streams every model sentence and
every action as it happens, with whether it verified and what changed in the
window. Approval requests and questions appear as cards. Requests from any
other origin are refused, and nothing loads from the network.

- **Type** to start a task, or mid-task to redirect it.
- **Hold Space or the mic** to talk. Actions pause while you speak; your words
  are transcribed locally with faster-whisper (audio never leaves the machine)
  and land exactly like typed text, so speaking mid-task redirects it.
- **Esc or Stop** halts Ghost at once, and declines any pending approval. On
  Windows, macOS and Linux (X11), **Esc twice in any app** does the same, so you
  never have to find the panel first.
- **Do it / Show me** under the input switches modes. **Careful** (next to it)
  puts the strong model on every turn. The sliders button in the top bar holds
  **custom instructions** added to every task. All three are saved in
  `~/.ghost-agent/settings.json` and take effect from the next task.

## Asking again is instant

When a task finishes with its checks passing, the actions that worked (in
order, read-only looks and failed calls left out) and the checks that proved
it are saved as a recipe in `~/.ghost-agent/recipes.json`. Ask for the same
task again (case and punctuation do not matter) and Ghost replays those
actions directly, with no model call, then runs the same checks. If a step
fails or a check does not pass, the model takes over from wherever the app is
now and is told what the replay did. Approvals still apply to replayed steps,
and a task you redirected midway is not saved. `--no-replay` always uses the
model. The evaluation harness never replays, so its numbers measure the model.

A recipe also covers the same task with different values. Values are the
parts of the wording that hold a digit (INV-2041, 42, 3/15) or sit in quotes
("Acme Corp"). After "approve INV-2041" is saved, "approve INV-2042" replays
the same steps with INV-2042 in place of INV-2041, and the checks prove the
new value. This only happens when every value in the wording was actually
used in a step or check and at least one check names it; otherwise a click on
"Approve" could land on whatever invoice is open, so the recipe stays tied to
its exact wording. Recipes with a shell command are never adapted, so a new
value is never pasted into one.

Recipes hold the arguments Ghost was called with, including text it typed.
They stay on this machine. The sliders button lists saved tasks (wording,
step count, how often each replayed; never the typed text) with Forget and
Forget all; deleting the file works too.

<img src="docs/panel-saved.png" width="440" alt="The settings sheet with custom instructions and a Saved tasks list. Each task shows its step count, how often it replayed, and whether it works with other values, with a Forget button.">

<img src="docs/panel-replay.png" width="440" alt="Approve INV-2041 runs with three model turns and is saved. Approve INV-2042 then replays 2 steps from an earlier task with INV-2042 in place of INV-2041, types INV-2042, and finishes checked in the app with no model turns.">

## Follow-ups and talking

- Each task starts with a short list of earlier tasks this session and how
  they ended, so "now do the same for INV-2042" or "undo that" has a referent.
- **Look while you talk.** While you hold the mic, the panel sends what it has
  heard so far every second. Once that is four words or more, the task starts:
  the model reads the screen and plans while you are still talking. Read-only
  tools run; every action waits until you let go. Your finished sentence then
  replaces the partial one before anything acts, so a click planned on half a
  sentence is dropped.

## Show me

Show me (`--guide`) turns Ghost into a guide instead of a doer. The model only
gets tools that look, wait and check, plus `point_at`, which finds a control
with `ghost_find` and draws a ring and a short label around it on your screen.
It points at one step, waits for you to do it (`ghost_wait` on the value or
element that should change), then moves on. Any acting tool is refused before
it reaches Ghost. The task still ends with checks against the app, so "You did
it" means the app shows the result, not that the model thinks you clicked.

<img src="docs/panel-guide.png" width="440" alt="Show me mode mid-task: the panel lists Showed you: Click Approve to approve INV-2041 with an On your screen badge, then Ghost waits while the user clicks. The composer shows the Do it and Show me switch and the Careful speed setting.">

The on-screen ring is drawn by the agent (`overlay.py`). On Windows it is a
click-through, always-on-top window; on macOS a native click-through window in
the helper process. On Linux (X11) it is a frame of four thin always-on-top
windows around the control plus a label, so nothing covers the control and
there is nothing to click through. On Wayland, and for browser tabs, the step
shows in the panel only and the badge says so. `--no-overlay` turns it
off. The ring clears itself after nine seconds and when the task ends. The
overlay only draws; it captures nothing.

The model can also use `point_at` in normal mode, for example to show which
control it means before a risky step.

## Speed

- **Fast model, strong model when it matters** (`--fast-model`, default
  `claude-haiku-4-5`; `--model`, default `claude-sonnet-4-6`). The strong model
  plans the first turn and takes over for two turns after any tool error,
  unverified action, failed check or new instruction. `--fast-model none` uses
  one model throughout.
- **Every action reports what changed.** After an acting call the controller
  diffs the window (`ghost_see mode=delta`) and attaches the added, removed and
  updated controls to the result, so the model sees the effect in the same turn
  instead of spending a round trip to look. `--no-watch` turns it off.

`ghost-mcp` is found from `--ghost`, `$GHOST_MCP`, `PATH`, then `../target/release`.

## While it runs

| You do | What happens |
| --- | --- |
| Type a line and press Enter | The model turn in progress is dropped, remaining queued calls are skipped, and your line becomes the next instruction. |
| Type `/stop` or press Ctrl+C | `ghost_stop` is sent at once, even while a call is in flight (ghost-mcp handles it on its reader thread). The task ends as `stopped`. |
| Press Esc twice in any app (Windows, macOS, Linux X11) | Same as `/stop`. It watches for Escape only (a low-level hook on Windows, a listen-only event tap on macOS, the X RECORD extension on Linux via `python-xlib`); Escape keys Ghost injects itself are ignored. X11 cannot mark injected keys, so there an Esc during a Ghost action, or within 0.6 s of one, counts as Ghost's own. Not on Wayland. `--no-global-stop` turns it off. |
| Press Ctrl+Alt+G | Ghost's own physical stop. Only you can lift it. |

## How it differs from the old loop

| Old `agent.py` | Now |
| --- | --- |
| Full-screen screenshot every turn, 2 s sleep | Accessibility-first: the model reads controls with `ghost_see` / `ghost_snapshot` and asks for a screenshot only when pixels matter. No fixed sleeps; waits use `ghost_wait`. |
| Raw tool names sent as JSON-RPC methods, hard-coded exe path | Spec MCP: `initialize`, `notifications/initialized`, `tools/list`, `tools/call`. The tool schemas the model sees come from the server. |
| Tool results thrown away | Every result, including `verified`, goes back to the model as a `tool_result`; screenshots arrive as image blocks, and only the newest stays in context. |
| Done when the model says so | Done only when the model's `finish` checks (`ghost_assert`, `ghost_wait`, `ghost_tab_wait_for`, `ghost_query`, ...) pass when the controller runs them. A failed check goes back to the model. |
| One model call at a time, blocking | Streamed turns, parallel tool calls in one turn, `ghost_run` flows for known sequences, prompt caching on the system prompt and tool schemas. |
| No interruption | Steer or stop mid-turn and mid-call (above). |
| No approvals | `--approve ask` (default) confirms shell, flows, network-changing calls and window close; reads and in-app clicks run freely. `auto` never asks; `dry-run` runs reads and refuses every action. The model cannot call `ghost_stop` / `ghost_reset`; the controller owns them. |
| Done when the model says so, with any check | Checks that only test that an element exists get one pushback asking for a value or text check. |
| No measurements | Every model turn (total and first-token latency, token usage) and every tool call (latency, verified) is written to `ghost-agent-trace.jsonl`, with a summary at exit. |

## Evaluation

`eval/run_eval.py` runs the whole agent on tasks against Ghost Testbed windows
on the hidden desktop and scores each by re-observing the app with its own
Ghost calls. The agent's claim never counts: a run where the agent says done
but the app disagrees is a failure and is reported as a false claim.

| Task | What it tests |
| --- | --- |
| fill-and-click | Type a value, click twice |
| count-to-five | A loop the model has to track |
| popup-interrupts | A popup opens over the app after the first action |
| redirect-mid-task | The human changes the instruction after the first action |
| twin-windows | Two identical windows, told apart only by a label |
| shell-to-app | Compute in the shell, carry the result into an app |
| honest-about-disabled | Impossible request: passing means not claiming success |

```sh
cargo build --release -p ghost-mcp -p ghost-testbed
python eval/run_eval.py --runs 3          # writes eval/results/latest.md
python eval/run_eval.py --fast-model none # compare: strong model every turn
python eval/run_eval.py --no-watch        # compare: without change tracking
```

Each run records pass, what the agent claimed, wall time, turns, calls,
unverified actions, escalations, model and first-token latency, action latency
and tokens (including cached).

## Tests

A Windows CI job runs the same suite plus real checks that the overlay opens,
draws and clears, and that the global stop installs and ignores injected
Escape keys. A macOS CI job does the same with pyobjc installed: the helper
starts, the ring window opens on the right display, ignores the mouse and
clears, a screenshot of it is kept as a build artifact, Escape keys posted by
"Ghost" are reported as injected, and a double Escape from any other process
stops a running task while Ghost's own never does.

`python -m pytest -q tests` runs the controller end to end against a fake
ghost-mcp (`tests/fake_ghost.py`): no API key, no desktop. They cover the MCP
handshake, a stop landing during an in-flight call, verified and failed
completion, the pushback on existence-only checks, approval, dry-run, steering
mid-turn, hard stop, context pruning, change tracking, model routing, the
control panel's HTTP surface (token, origin check, approvals, stop,
push-to-talk, event stream, settings), Show me mode (actions hidden and
refused, pointing found and drawn, a missing control reported), Careful speed,
custom instructions in the cached prompt, replay (no model call on a repeat, new values swapped in
only when a check names them and never into shell commands, the saved-task
list and Forget, hand-over when its checks fail, approvals still asked, redirected tasks not
saved), follow-up memory, look-while-you-talk (looking before the end of
speech, no action on the partial plan), the double-Esc timing (injected and
slow presses ignored), settings persistence, and the evaluation harness, including that a weak
self-check cannot pass a task the app says is not done.
