"""Settings that survive restarts: mode, speed and custom instructions.

Stored as JSON in ~/.ghost-agent/settings.json (or $GHOST_AGENT_HOME), on
this machine only. Command-line flags override what is saved.
"""
from __future__ import annotations

import json
import os
from pathlib import Path

DEFAULTS = {"mode": "do", "speed": "fast", "instructions": ""}


def path() -> Path:
    return Path(os.environ.get("GHOST_AGENT_HOME") or Path.home() / ".ghost-agent") / "settings.json"


def load() -> dict:
    try:
        data = json.loads(path().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return dict(DEFAULTS)
    return {k: data.get(k, v) if isinstance(data.get(k, v), type(v)) else v for k, v in DEFAULTS.items()}


def save(s: dict) -> None:
    p = path()
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(".tmp")
    tmp.write_text(json.dumps({k: s.get(k, v) for k, v in DEFAULTS.items()}, indent=2), encoding="utf-8")
    os.replace(tmp, p)
