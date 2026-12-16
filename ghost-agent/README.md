# ghost-agent

A live desktop agent on Ghost. You give it a task, it works the apps in the
background through Ghost's MCP tools, and you can redirect or stop it at any
moment. It reports a task done only when checks it names pass against the app.

```sh
pip install -r requirements.txt
export ANTHROPIC_API_KEY=...
python agent.py                    # live session
python agent.py --task "Approve INV-2041 in Invoice Editor"
python agent.py --tasks tasks-example.json --approve auto
```

`ghost-mcp` is found from `--ghost`, `$GHOST_MCP`, `PATH`, then `../target/release`.

## While it runs

| You do | What happens |
| --- | --- |
| Type a line and press Enter | The model turn in progress is dropped, remaining queued calls are skipped, and your line becomes the next instruction. |
| Type `/stop` or press Ctrl+C | `ghost_stop` is sent at once, even while a call is in flight (ghost-mcp handles it on its reader thread). The task ends as `stopped`. |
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
| No measurements | Every model turn (total and first-token latency, token usage) and every tool call (latency, verified) is written to `ghost-agent-trace.jsonl`, with a summary at exit. |

## Tests

`python -m pytest -q tests` runs the controller end to end against a fake
ghost-mcp (`tests/fake_ghost.py`): no API key, no desktop. They cover the MCP
handshake, a stop landing during an in-flight call, verified and failed
completion, approval, dry-run, steering mid-turn, hard stop, and context pruning.
