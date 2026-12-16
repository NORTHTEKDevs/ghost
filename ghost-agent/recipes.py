"""Verified tasks become recipes Ghost can replay without the model.

When a task finishes with every check passing, the actions that worked (in
order, failures and read-only calls left out) and the checks that proved it
are saved under the task's wording. Asking for the same task again replays
those actions directly, which takes only as long as the app does, then runs
the same checks. If a step fails or a check does not pass, the model takes
over from wherever the app is now.

A recipe also covers the same task with different values. Values are the
parts of the wording that hold a digit (INV-2041, 42, 3/15) or sit in quotes
("Acme Corp"). If every value in the original wording appears in the saved
steps or checks, and at least one appears in a check, then "approve INV-2042"
replays the INV-2041 recipe with INV-2042 put in its place everywhere, and the
checks prove the new value. Values that never reached the app, or checks that
would not notice a different value, keep the recipe to its exact wording, and
so does any recipe with a shell command: a new value is never pasted into one.

Recipes live in ~/.ghost-agent/recipes.json (or $GHOST_AGENT_HOME) on this
machine only. They hold the arguments Ghost was called with, including any
text it typed; delete the file to forget them.
"""
from __future__ import annotations

import json
import os
import re
import threading
import time
from functools import wraps
from pathlib import Path

MAX_RECIPES = 200
MAX_STEPS = 60


def normalize(task: str) -> str:
    return re.sub(r"\s+", " ", re.sub(r"[^\w\s-]", " ", task.lower())).strip()


_QUOTED = r'"([^"]{1,200})"|\u201c([^\u201d]{1,200})\u201d|(?<!\w)\'([^\']{1,200})\'(?!\w)'
_DIGITS = r"([^\s\"\u201c\u201d]*\d[^\s\"\u201c\u201d]*)"
_VALUE = re.compile(_QUOTED + "|" + _DIGITS)
_EDGE = ".,;:!?()[]{}"


def values(task: str) -> list[str]:
    """The parts of a task that are values rather than wording, in order."""
    out = []
    for m in _VALUE.finditer(task):
        v = next(g for g in m.groups() if g is not None).strip()
        if m.group(4) is not None:
            v = v.strip(_EDGE)
        if v and v not in out:
            out.append(v)
    return out


def template(task: str) -> str:
    """The task's wording with each value replaced by a slot."""
    marked = _VALUE.sub(" zzslotzz ", task)
    return normalize(marked).replace("zzslotzz", "{}")


def _pattern(vals: list[str]) -> re.Pattern:
    alts = sorted(vals, key=len, reverse=True)  # longest first, so INV-20410 is not read as INV-2041
    return re.compile(r"(?<![\w])(" + "|".join(re.escape(v) for v in alts) + r")(?![\w])")


def _strings(obj):
    if isinstance(obj, str):
        yield obj
    elif isinstance(obj, dict):
        for v in obj.values():
            yield from _strings(v)
    elif isinstance(obj, list):
        for v in obj:
            yield from _strings(v)


def _bound(vals: list[str], steps: list[dict], checks: list[dict]) -> bool:
    """Every value reached the app, and the checks would notice a different one."""
    if not vals:
        return False
    seen = {m for s in _strings([steps, checks]) for m in _pattern(vals).findall(s)}
    in_checks = {m for s in _strings(checks) for m in _pattern(vals).findall(s)}
    return seen == set(vals) and bool(in_checks)


def _swap(obj, pat: re.Pattern, mapping: dict):
    if isinstance(obj, str):
        return pat.sub(lambda m: mapping[m.group(1)], obj)
    if isinstance(obj, dict):
        return {k: _swap(v, pat, mapping) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_swap(v, pat, mapping) for v in obj]
    return obj


def _locked(fn):
    @wraps(fn)
    def inner(self, *a, **kw):
        with self.lock:  # the panel lists and forgets while a task may be saving
            return fn(self, *a, **kw)
    return inner


class Recipes:
    def __init__(self, path: str | os.PathLike | None = None):
        home = Path(os.environ.get("GHOST_AGENT_HOME") or Path.home() / ".ghost-agent")
        self.path = Path(path) if path else home / "recipes.json"
        self.lock = threading.RLock()
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
            self.items: dict = data if isinstance(data, dict) else {}
        except (OSError, ValueError):
            self.items = {}

    @_locked
    def get(self, task: str) -> dict | None:
        """The recipe for this task, adapted to its values when only the values differ."""
        r = self.items.get(normalize(task))
        if isinstance(r, dict) and r.get("steps") and r.get("checks"):
            return r
        new = values(task)
        if not new:
            return None
        tpl = template(task)
        best = None
        for r in self.items.values():
            if not (isinstance(r, dict) and r.get("steps") and r.get("checks") and r.get("template") == tpl):
                continue
            old = r.get("values") or []
            if len(old) == len(new) and (best is None or r.get("saved", 0) > best.get("saved", 0)):
                best = r
        if best is None:
            return None
        mapping = dict(zip(best["values"], new))
        pat = _pattern(best["values"])
        adapted = dict(best)
        adapted["steps"] = _swap(best["steps"], pat, mapping)
        adapted["checks"] = _swap(best["checks"], pat, mapping)
        adapted["summary"] = _swap(best.get("summary", ""), pat, mapping)
        adapted["adapted"] = {o: n for o, n in mapping.items() if o != n}
        adapted["source"] = best["task"]
        return adapted

    @_locked
    def list(self) -> list[dict]:
        """What is saved, newest first, without the step arguments."""
        rows = [{"task": r.get("task", k), "steps": len(r.get("steps") or []), "replays": r.get("replays", 0),
                 "saved": r.get("saved", 0), "seconds": r.get("seconds"), "general": bool(r.get("template")), "_i": i}
                for i, (k, r) in enumerate(self.items.items()) if isinstance(r, dict)]
        rows.sort(key=lambda x: (x["saved"], x["_i"]), reverse=True)  # later saves win ties (coarse clocks)
        for r in rows:
            del r["_i"]
        return rows

    @_locked
    def forget_all(self) -> int:
        n = len(self.items)
        self.items = {}
        self._save()
        return n

    @_locked
    def put(self, task: str, steps: list[dict], checks: list[dict], seconds: float,
            summary: str = "") -> dict | None:
        if not steps or not checks or len(steps) > MAX_STEPS:
            return None
        key = normalize(task)
        old = self.items.get(key, {})
        rec = {"task": task, "steps": steps, "checks": checks, "seconds": seconds, "summary": summary,
               "saved": time.time(), "replays": old.get("replays", 0)}
        vals = values(task)
        # Never paste a new value into a shell command.
        if not any(st.get("name") == "ghost_shell" for st in steps) and _bound(vals, steps, checks):
            rec["template"], rec["values"] = template(task), vals
        self.items[key] = rec
        if len(self.items) > MAX_RECIPES:
            for k in sorted(self.items, key=lambda k: self.items[k].get("saved", 0))[: len(self.items) - MAX_RECIPES]:
                del self.items[k]
        self._save()
        return rec

    @_locked
    def bump(self, task: str) -> None:
        r = self.items.get(normalize(task))
        if r:
            r["replays"] = r.get("replays", 0) + 1
            self._save()

    @_locked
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
