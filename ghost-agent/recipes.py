"""Verified tasks become recipes Ghost can replay without the model.

When a task finishes with every check passing, the actions that worked (in
order, failures and read-only calls left out) and the checks that proved it
are saved under the task's wording. Asking for the same task again replays
those actions directly, which takes only as long as the app does, then runs
the same checks. If a step fails or a check does not pass, the model takes
over from wherever the app is now.

Recipes live in ~/.ghost-agent/recipes.json (or $GHOST_AGENT_HOME) on this
machine only. They hold the arguments Ghost was called with, including any
text it typed; delete the file to forget them.
"""
from __future__ import annotations

import json
import os
import re
import time
from pathlib import Path

MAX_RECIPES = 200
MAX_STEPS = 60


def normalize(task: str) -> str:
    return re.sub(r"\s+", " ", re.sub(r"[^\w\s-]", " ", task.lower())).strip()


class Recipes:
    def __init__(self, path: str | os.PathLike | None = None):
        home = Path(os.environ.get("GHOST_AGENT_HOME") or Path.home() / ".ghost-agent")
        self.path = Path(path) if path else home / "recipes.json"
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
            self.items: dict = data if isinstance(data, dict) else {}
        except (OSError, ValueError):
            self.items = {}

    def get(self, task: str) -> dict | None:
        r = self.items.get(normalize(task))
        return r if isinstance(r, dict) and r.get("steps") and r.get("checks") else None

    def put(self, task: str, steps: list[dict], checks: list[dict], seconds: float,
            summary: str = "") -> dict | None:
        if not steps or not checks or len(steps) > MAX_STEPS:
            return None
        key = normalize(task)
        old = self.items.get(key, {})
        rec = {"task": task, "steps": steps, "checks": checks, "seconds": seconds, "summary": summary,
               "saved": time.time(), "replays": old.get("replays", 0)}
        self.items[key] = rec
        if len(self.items) > MAX_RECIPES:
            for k in sorted(self.items, key=lambda k: self.items[k].get("saved", 0))[: len(self.items) - MAX_RECIPES]:
                del self.items[k]
        self._save()
        return rec

    def bump(self, task: str) -> None:
        r = self.items.get(normalize(task))
        if r:
            r["replays"] = r.get("replays", 0) + 1
            self._save()

    def forget(self, task: str) -> bool:
        if self.items.pop(normalize(task), None) is None:
            return False
        self._save()
        return True

    def _save(self) -> None:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            tmp = self.path.with_suffix(".tmp")
            tmp.write_text(json.dumps(self.items, indent=1), encoding="utf-8")
            os.replace(tmp, self.path)
        except OSError:
            pass  # a read-only home must never break a task
