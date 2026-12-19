"""macOS helper: the pointing overlay and the double-Esc stop, in their own process.

AppKit only draws from a process's main thread, and the agent's main thread is
busy running tasks, so on a Mac both features live in this small child
process. The agent talks to it over stdin and stdout, one JSON object per line.

  agent -> helper   {"op": "show", "rect": [l, t, r, b], "label": "..."}
                    {"op": "clear"} | {"op": "state"} | {"op": "quit"}
  helper -> agent   {"ready": true, "overlay": bool, "stop": bool, "error": "..."}
                    {"event": "esc", "injected": bool}
                    {"ack": "show" | "clear" | "state", ...}

Overlay: one borderless, transparent, click-through window per display, above
full-screen apps and on every Space. Rects are Ghost's screen points (origin at
the top left of the main display, y down), converted to each display here.

Stop: a listen-only Quartz event tap that reports Escape key-downs and nothing
else. No other key is read, and the tap can never block or change a key.
Ghost's engine posts keys from the HID system source, so they look like a
keyboard; a key whose source process is the ghost-mcp server the agent
started, or that carries Ghost's user-data tag, is reported as injected so
the agent can never stop itself. macOS asks for Input Monitoring for the app
that launched the agent (your terminal) the first time.

Needs pyobjc: pip install pyobjc-framework-Cocoa pyobjc-framework-Quartz
Without it, or off macOS, the agent falls back to panel-only pointing and the
panel's Esc.
"""
from __future__ import annotations

import atexit
import json
import os
import subprocess
import sys
import threading
from collections.abc import Callable

GHOST_TAG = 0x47485354  # "GHST" in kCGEventSourceUserData marks a key Ghost sent
ESC_KEYCODE = 53
HOLD_S = 9.0  # a ring clears itself after this long
INSTALL_HINT = "pip install pyobjc-framework-Cocoa pyobjc-framework-Quartz"


# ---------------------------------------------------------------------------
# Agent side: a client for the helper process
# ---------------------------------------------------------------------------
class MacHelper:
    """Starts the helper and relays its messages. Thread-safe; never raises."""

    def __init__(self, overlay: bool = True, stop: bool = True, ghost_pids: tuple[int, ...] = (),
                 prompt: bool = False, cmd: list[str] | None = None, timeout: float = 10.0):
        self.info: dict = {"overlay": False, "stop": False, "error": "helper did not start"}
        self.on_esc: Callable[[bool], None] | None = None
        self._lock = threading.Lock()
        self._acks: list[dict] = []
        self._ack = threading.Condition()
        self._ready = threading.Event()
        args = (cmd or [sys.executable, os.path.abspath(__file__)]) + [
            "--ghost-pids", ",".join(str(p) for p in ghost_pids if p)]
        if not overlay:
            args.append("--no-overlay")
        if not stop:
            args.append("--no-stop")
        if prompt:
            args.append("--prompt")
        try:
            self.proc = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                         stderr=subprocess.DEVNULL, text=True, bufsize=1)
        except OSError as e:
            self.proc = None
            self.info["error"] = f"could not start the helper: {e}"
            return
        threading.Thread(target=self._read, name="ghost-mac-helper", daemon=True).start()
        self._ready.wait(timeout)
        atexit.register(self.close)

    @property
    def overlay_ok(self) -> bool:
        return bool(self.info.get("overlay"))

    @property
    def stop_ok(self) -> bool:
        return bool(self.info.get("stop"))

    @property
    def error(self) -> str:
        return str(self.info.get("error") or "")

    def send(self, msg: dict) -> bool:
        if self.proc is None or self.proc.poll() is not None or self.proc.stdin is None:
            return False
        try:
            with self._lock:
                self.proc.stdin.write(json.dumps(msg) + "\n")
                self.proc.stdin.flush()
            return True
        except (OSError, ValueError):
            return False

    def request(self, msg: dict, timeout: float = 3.0) -> dict | None:
        """Send and wait for the matching ack (used by tests and `state`)."""
        with self._ack:
            self._acks.clear()
        if not self.send(msg):
            return None
        with self._ack:
            self._ack.wait_for(lambda: any(a.get("ack") == msg["op"] for a in self._acks), timeout)
            return next((a for a in self._acks if a.get("ack") == msg["op"]), None)

    def close(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            self.send({"op": "quit"})
            try:
                self.proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def _read(self) -> None:
        assert self.proc is not None and self.proc.stdout is not None
        for raw in self.proc.stdout:
            try:
                msg = json.loads(raw)
            except ValueError:
                continue
            if msg.get("ready"):
                self.info = msg
                self._ready.set()
            elif msg.get("event") == "esc":
                cb = self.on_esc
                if cb:
                    try:
                        cb(bool(msg.get("injected")))
                    except Exception:
                        pass
            elif "ack" in msg:
                with self._ack:
                    self._acks.append(msg)
                    self._ack.notify_all()
        self._ready.set()  # the helper exited before saying it was ready


_shared: MacHelper | None = None


def start(**kw) -> MacHelper:
    """Start the one helper this agent uses (overlay and stop share it)."""
    global _shared
    if _shared is None:
        _shared = MacHelper(**kw)
    return _shared


def shared() -> MacHelper | None:
    return _shared


# ---------------------------------------------------------------------------
# Helper side: runs in the child process, on its main thread
# ---------------------------------------------------------------------------
def view_rect(rect: list[float], screen_frame: tuple[float, float, float, float],
              main_height: float) -> tuple[float, float, float, float]:
    """Ghost's top-left, y-down screen points -> a flipped view on one display.

    screen_frame is the display's Cocoa frame (x, y, w, h; origin bottom left of
    the main display, y up). Pure arithmetic, so it is tested on every OS.
    """
    x, y, _w, h = screen_frame
    top = main_height - (y + h)  # the display's top edge in Ghost's coordinates
    l, t, r, b = rect
    return (l - x, t - top, r - x, b - top)


def pick_screen(rect: list[float], frames: list[tuple[float, float, float, float]], main_height: float) -> int:
    """The display holding the rect's center; the main display if none does."""
    cx, cy = (rect[0] + rect[2]) / 2, (rect[1] + rect[3]) / 2
    for i, (x, y, w, h) in enumerate(frames):
        top = main_height - (y + h)
        if x <= cx < x + w and top <= cy < top + h:
            return i
    return 0


def main(argv: list[str]) -> None:
    out_lock = threading.Lock()

    def emit(obj: dict) -> None:
        with out_lock:
            sys.stdout.write(json.dumps(obj) + "\n")
            sys.stdout.flush()

    want_overlay = "--no-overlay" not in argv
    want_stop = "--no-stop" not in argv
    prompt = "--prompt" in argv
    pids: set[int] = set()
    if "--ghost-pids" in argv:
        i = argv.index("--ghost-pids")
        if i + 1 < len(argv):
            pids = {int(p) for p in argv[i + 1].split(",") if p.strip().isdigit()}

    if sys.platform != "darwin":
        emit({"ready": True, "overlay": False, "stop": False, "error": "not macOS"})
        return
    try:
        import objc
        import Quartz
        from AppKit import (NSApplication, NSAttributedString, NSBezierPath, NSColor, NSFont,
                            NSFontAttributeName, NSForegroundColorAttributeName, NSScreen, NSView, NSWindow)
        from Foundation import NSMakePoint, NSMakeRect
        from PyObjCTools import AppHelper
    except ImportError as e:
        emit({"ready": True, "overlay": False, "stop": False, "error": f"pyobjc missing ({e}); {INSTALL_HINT}"})
        return

    app = NSApplication.sharedApplication()
    app.setActivationPolicy_(1)  # accessory: no Dock icon or menu bar, may still show windows

    # -- overlay -------------------------------------------------------------
    class RingView(NSView):
        def initWithFrame_(self, frame):
            self = objc.super(RingView, self).initWithFrame_(frame)
            if self is None:
                return None
            self.ring = None
            self.label = ""
            return self

        def isFlipped(self):
            return True  # y down, like Ghost's coordinates

        def drawRect_(self, _dirty):
            if not self.ring:
                return
            l, t, r, b = self.ring
            pad = 6
            ring = NSBezierPath.bezierPathWithOvalInRect_(NSMakeRect(l - pad * 2, t - pad, r - l + pad * 4, b - t + pad * 2))
            ring.setLineWidth_(4)
            NSColor.colorWithSRGBRed_green_blue_alpha_(0.039, 0.518, 1.0, 1.0).setStroke()
            ring.stroke()
            if self.label:
                attrs = {NSFontAttributeName: NSFont.boldSystemFontOfSize_(13),
                         NSForegroundColorAttributeName: NSColor.whiteColor()}
                text = NSAttributedString.alloc().initWithString_attributes_(self.label, attrs)
                size = text.size()
                height = self.bounds().size.height
                ty = b + pad + 10 if b + 60 < height else t - pad - 40
                box = NSMakeRect(l - 10, ty - 6, size.width + 20, size.height + 12)
                NSColor.colorWithSRGBRed_green_blue_alpha_(0.067, 0.067, 0.067, 0.94).setFill()
                NSBezierPath.bezierPathWithRoundedRect_xRadius_yRadius_(box, 8, 8).fill()
                text.drawAtPoint_(NSMakePoint(l, ty))

    windows: list = []  # (window, view, frame)
    main_height = 0.0
    if want_overlay:
        screens = list(NSScreen.screens() or [])
        if screens:
            main_height = screens[0].frame().size.height
        for s in screens:
            f = s.frame()
            frame = (f.origin.x, f.origin.y, f.size.width, f.size.height)
            w = NSWindow.alloc().initWithContentRect_styleMask_backing_defer_(f, 0, 2, False)  # borderless, buffered
            w.setOpaque_(False)
            w.setBackgroundColor_(NSColor.clearColor())
            w.setHasShadow_(False)
            w.setIgnoresMouseEvents_(True)  # clicks go to the app underneath
            w.setLevel_(1000)  # screen-saver level: above full-screen apps
            # every Space, stationary, beside full-screen apps, out of Cmd+Tab and Exposé
            w.setCollectionBehavior_((1 << 0) | (1 << 4) | (1 << 6) | (1 << 8))
            w.setReleasedWhenClosed_(False)
            v = RingView.alloc().initWithFrame_(NSMakeRect(0, 0, f.size.width, f.size.height))
            w.setContentView_(v)
            windows.append((w, v, frame))
    token = [0]

    def clear() -> None:
        for w, v, _f in windows:
            v.ring = None
            v.setNeedsDisplay_(True)
            w.orderOut_(None)

    def show(rect: list[float], label: str) -> int:
        clear()
        i = pick_screen(rect, [f for _w, _v, f in windows], main_height)
        w, v, f = windows[i]
        v.ring = view_rect(rect, f, main_height)
        v.label = label[:120]
        v.setNeedsDisplay_(True)
        w.orderFrontRegardless()
        token[0] += 1
        mine = token[0]
        AppHelper.callLater(HOLD_S, lambda: clear() if token[0] == mine else None)
        return i

    # -- stop ----------------------------------------------------------------
    stop_ok, error = False, ""
    tap_ref: list = [None]

    def on_key(_proxy, etype, event, _refcon):
        if etype in (Quartz.kCGEventTapDisabledByTimeout, Quartz.kCGEventTapDisabledByUserInput):
            if tap_ref[0] is not None:
                Quartz.CGEventTapEnable(tap_ref[0], True)
            return event
        if etype == Quartz.kCGEventKeyDown:
            code = Quartz.CGEventGetIntegerValueField(event, Quartz.kCGKeyboardEventKeycode)
            repeat = Quartz.CGEventGetIntegerValueField(event, Quartz.kCGKeyboardEventAutorepeat)
            if code == ESC_KEYCODE and not repeat:
                pid = Quartz.CGEventGetIntegerValueField(event, Quartz.kCGEventSourceUnixProcessID)
                tag = Quartz.CGEventGetIntegerValueField(event, Quartz.kCGEventSourceUserData)
                emit({"event": "esc", "injected": bool(pid in pids or tag == GHOST_TAG)})
        return event  # listen-only: the key always reaches the app

    if want_stop:
        allowed = True
        if hasattr(Quartz, "CGPreflightListenEventAccess"):
            allowed = bool(Quartz.CGPreflightListenEventAccess())
            if not allowed and prompt and hasattr(Quartz, "CGRequestListenEventAccess"):
                Quartz.CGRequestListenEventAccess()  # macOS shows its Input Monitoring prompt once
        tap = Quartz.CGEventTapCreate(Quartz.kCGSessionEventTap, Quartz.kCGHeadInsertEventTap,
                                      Quartz.kCGEventTapOptionListenOnly, 1 << Quartz.kCGEventKeyDown, on_key, None)
        if tap is None:
            error = ("double Esc needs Input Monitoring for the app that started Ghost (System Settings > "
                     "Privacy & Security > Input Monitoring), then a restart")
        else:
            tap_ref[0] = tap
            src = Quartz.CFMachPortCreateRunLoopSource(None, tap, 0)
            Quartz.CFRunLoopAddSource(Quartz.CFRunLoopGetCurrent(), src, Quartz.kCFRunLoopCommonModes)
            Quartz.CGEventTapEnable(tap, True)
            stop_ok = True
            if not allowed:
                error = "the stop tap exists but Input Monitoring is off, so Escape may not arrive"

    # -- protocol ------------------------------------------------------------
    def handle(msg: dict) -> None:
        try:
            _handle(msg)
        except Exception as e:  # a bad message must never take the helper down
            emit({"ack": str(msg.get("op")), "ok": False, "error": str(e)[:200]})

    def _handle(msg: dict) -> None:
        op = msg.get("op")
        if op == "show" and windows:
            try:
                rect = [float(x) for x in msg.get("rect", [])][:4]
                i = show(rect, str(msg.get("label") or "")) if len(rect) == 4 else -1
            except (TypeError, ValueError):
                i = -1
            emit({"ack": "show", "ok": i >= 0, "screen": i})
        elif op == "clear":
            clear()
            emit({"ack": "clear", "ok": True})
        elif op == "state":
            vis = [i for i, (w, v, _f) in enumerate(windows) if w.isVisible() and v.ring]
            ring = windows[vis[0]][1].ring if vis else None
            emit({"ack": "state", "visible": vis, "ring": list(ring) if ring else None,
                  "ignores_mouse": all(w.ignoresMouseEvents() for w, _v, _f in windows),
                  "screens": [list(f) for _w, _v, f in windows], "stop": stop_ok})
        elif op == "quit":
            os._exit(0)
        elif op == "show":
            emit({"ack": "show", "ok": False, "screen": -1})

    def reader() -> None:
        for line in sys.stdin:
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            AppHelper.callAfter(handle, msg)
        os._exit(0)  # the agent went away

    threading.Thread(target=reader, daemon=True).start()
    emit({"ready": True, "overlay": bool(windows), "stop": stop_ok,
          "error": error or ("" if windows or not want_overlay else "no displays")})
    app.run()


if __name__ == "__main__":
    main(sys.argv[1:])
