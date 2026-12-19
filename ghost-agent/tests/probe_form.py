"""Scripted (no model) probe of the GhostAgentCheck form through real ghost-mcp.

Prints what each targeting style does, so a platform's quirks show up in CI logs.
With GHOST_PROBE_STRICT=1 it fails unless typing by name and role reads back exactly,
the call the agent's prompt tells a model to make.
"""
import json
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from ghost_mcp import GhostMCP  # noqa: E402

W = "GhostAgentCheck"
g = GhostMCP([os.environ["GHOST_MCP"]]).initialize()


results: dict[str, bool] = {}


def show(label, name, args):
    try:
        r = g.call(name, args, timeout=60)
        print(f"{label}: ok={r.ok} {r.text[:600]}", flush=True)
        results[label] = r.ok
    except Exception as e:  # noqa: BLE001
        print(f"{label}: raised {e}", flush=True)
        results[label] = False


show("list", "ghost_window", {"op": "list"})
show("see", "ghost_see", {"window": W, "mode": "text"})
show("find name", "ghost_find", {"window": W, "name": "Name"})
show("find role", "ghost_find", {"window": W, "role": "edit"})
for i, extra in enumerate([{}, {"role": "edit"}, {"role": "edit", "index": 0}]):
    show(f"act {extra}", "ghost_act", {"window": W, "name": "Name", "action": "type",
                                       "text_input": f"Ada{i}", **extra})
    show(f"  assert {extra}", "ghost_assert", {"window": W, "predicate": "value-equals", "name": "Name",
                                              "role": "edit", "text": f"Ada{i}"})
show("act role only", "ghost_act", {"window": W, "role": "edit", "action": "type", "text_input": "Ada Lovelace"})
show("  assert", "ghost_assert", {"window": W, "predicate": "value-equals", "name": "Name", "role": "edit",
                                  "text": "Ada Lovelace"})
print("tools:", json.dumps(sorted(t["name"] for t in g.tools)))
g.close()
needed = ["act {'role': 'edit'}", "  assert {'role': 'edit'}"]
if os.environ.get("GHOST_PROBE_STRICT") == "1" and not all(results.get(k) for k in needed):
    print("FAIL: typing by name and role did not read back", flush=True)
    sys.exit(1)
