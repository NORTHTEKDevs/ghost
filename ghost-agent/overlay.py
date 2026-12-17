"""On-screen pointing: a ring and a label drawn over the real desktop.

Ghost's engine has no overlay of its own, so the agent draws one: a
full-screen, always-on-top, click-through Tk window whose background is a
transparent color key. Only the ring and label are visible, and clicks pass
straight through to the app underneath.

Windows uses this Tk window (layered + transparent window styles). macOS
uses a native click-through window in a helper process (mac_helper.py), since
AppKit only draws from a main thread. Linux on X11 has no portable
click-through window, so it draws a frame out of four thin borderless
windows around the control, plus a label: nothing covers the control itself,
so there is nothing to click through. On Wayland, or when none of these can
start, `make_overlay()` returns None and pointing shows up in the control
panel only. Nothing is captured or stored: the overlay only draws.
"""
from __future__ import annotations

import queue
import sys
import threading

KEY = "#ff00fe"  # transparent color key; never used for drawing
RING = "#0a84ff"
HOLD_MS = 9000  # a ring clears itself after this long


class TkOverlay:
    def __init__(self) -> None:
        self._q: queue.Queue = queue.Queue()
        self._ready = threading.Event()
        self.ok = False
        self._thread = threading.Thread(target=self._run, name="ghost-overlay", daemon=True)
        self._thread.start()
        self._ready.wait(5)

    # -- public, thread-safe -------------------------------------------------
    def show(self, rect: list[int], label: str = "") -> bool:
        if not self.ok:
            return False
        self._q.put(("show", rect, label))
        return True

    def clear(self) -> None:
        if self.ok:
            self._q.put(("clear",))

    def close(self) -> None:
        if self.ok:
            self._q.put(("quit",))
            self._thread.join(3)

    # -- Tk thread --------------------------------------------------------------
    def _run(self) -> None:
        try:
            if sys.platform == "win32":
                import ctypes

                try:  # physical pixels, so rings line up with Ghost's coordinates on scaled displays
                    ctypes.windll.shcore.SetProcessDpiAwareness(2)
                except Exception:
                    ctypes.windll.user32.SetProcessDPIAware()
            import tkinter as tk

            root = tk.Tk()
            root.overrideredirect(True)
            root.attributes("-topmost", True)
            w, h = root.winfo_screenwidth(), root.winfo_screenheight()
            x0, y0 = 0, 0
            if sys.platform == "win32":
                u = ctypes.windll.user32
                x0, y0 = u.GetSystemMetrics(76), u.GetSystemMetrics(77)  # virtual screen origin
                w, h = u.GetSystemMetrics(78), u.GetSystemMetrics(79)
                root.attributes("-transparentcolor", KEY)
            root.geometry(f"{w}x{h}+{x0}+{y0}")
            root.configure(bg=KEY)
            c = tk.Canvas(root, bg=KEY, highlightthickness=0, width=w, height=h)
            c.pack(fill="both", expand=True)
            root.update_idletasks()
            if sys.platform == "win32":
                hwnd = u.GetParent(root.winfo_id()) or root.winfo_id()
                GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_TRANSPARENT, WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE = (
                    -20, 0x80000, 0x20, 0x80, 0x08000000)
                style = u.GetWindowLongW(hwnd, GWL_EXSTYLE)
                u.SetWindowLongW(hwnd, GWL_EXSTYLE,
                                 style | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)
            root.withdraw()
        except Exception:
            self._ready.set()
            return
        self.ok = True
        self._ready.set()
        timer = [None]

        def clear():
            c.delete("all")
            root.withdraw()

        def pump():
            try:
                while True:
                    msg = self._q.get_nowait()
                    if msg[0] == "quit":
                        root.destroy()
                        return
                    if msg[0] == "clear":
                        clear()
                    elif msg[0] == "show":
                        _, rect, label = msg
                        c.delete("all")
                        l, t, r, b = (rect[0] - x0, rect[1] - y0, rect[2] - x0, rect[3] - y0)
                        pad = 6
                        c.create_oval(l - pad * 2, t - pad, r + pad * 2, b + pad, outline=RING, width=4)
                        if label:
                            ty = b + pad + 10 if b + 60 < h else t - pad - 40
                            txt = c.create_text(l, ty, text=label, anchor="nw", fill="white",
                                                font=("Segoe UI", 12, "bold"))
                            bx = c.bbox(txt)
                            bg = c.create_rectangle(bx[0] - 10, bx[1] - 6, bx[2] + 10, bx[3] + 6,
                                                    fill="#111111", outline="")
                            c.tag_lower(bg, txt)
                        root.deiconify()
                        root.attributes("-topmost", True)
                        if timer[0]:
                            root.after_cancel(timer[0])
                        timer[0] = root.after(HOLD_MS, clear)
            except queue.Empty:
                pass
            root.after(40, pump)

        root.after(40, pump)
        root.mainloop()
        # Drop every Tk object on this thread; freeing them from another thread aborts Tcl.
        timer[0] = None
        c = root = None
        import gc

        gc.collect()


def frame_geometry(rect, screen_w: int, screen_h: int, pad: int = 6, thick: int = 4):
    """Four (x, y, w, h) bars that frame `rect` [l, t, r, b] without covering it, clipped to the screen."""
    l, t, r, b = rect[0] - pad, rect[1] - pad, rect[2] + pad, rect[3] + pad
    bars = [(l - thick, t - thick, r - l + 2 * thick, thick),  # top
            (l - thick, b, r - l + 2 * thick, thick),          # bottom
            (l - thick, t, thick, b - t),                      # left
            (r, t, thick, b - t)]                              # right
    out = []
    for x, y, w, h in bars:
        x2, y2 = min(x + w, screen_w), min(y + h, screen_h)
        x, y = max(x, 0), max(y, 0)
        if x2 > x and y2 > y:
            out.append((x, y, x2 - x, y2 - y))
    return out


def label_origin(rect, label_h: int, screen_h: int, pad: int = 6) -> tuple[int, int]:
    """Below the control when there is room, otherwise above it."""
    below = rect[3] + pad + 10
    return (max(rect[0], 0), below if below + label_h < screen_h else max(rect[1] - pad - 10 - label_h, 0))


def x11_session() -> bool:
    import os

    return (sys.platform.startswith("linux") and bool(os.environ.get("DISPLAY"))
            and os.environ.get("XDG_SESSION_TYPE", "x11").lower() != "wayland")


class FrameOverlay:
    """Linux/X11: a frame of four borderless always-on-top windows, plus a label window."""

    def __init__(self) -> None:
        self._q: queue.Queue = queue.Queue()
        self._ready = threading.Event()
        self.ok = False
        self.windows: list = []  # for tests: the Tk toplevels, bars first, label last
        self._thread = threading.Thread(target=self._run, name="ghost-overlay", daemon=True)
        self._thread.start()
        self._ready.wait(5)

    show, clear, close = TkOverlay.show, TkOverlay.clear, TkOverlay.close

    def _run(self) -> None:
        try:
            import tkinter as tk

            root = tk.Tk()
            root.withdraw()
            sw, sh = root.winfo_screenwidth(), root.winfo_screenheight()

            def popup(bg):
                w = tk.Toplevel(root, bg=bg, highlightthickness=0, bd=0)
                w.overrideredirect(True)
                w.attributes("-topmost", True)
                w.withdraw()
                return w

            bars = [popup(RING) for _ in range(4)]
            tag = popup("#111111")
            text = tk.Label(tag, fg="white", bg="#111111", font=("Sans", 11, "bold"), padx=10, pady=5)
            text.pack()
            self.windows = bars + [tag]
        except Exception:
            self._ready.set()
            return
        self.ok = True
        self._ready.set()
        timer = [None]

        def clear():
            for w in self.windows:
                w.withdraw()

        def pump():
            try:
                while True:
                    msg = self._q.get_nowait()
                    if msg[0] == "quit":
                        root.destroy()
                        return
                    if msg[0] == "clear":
                        clear()
                    elif msg[0] == "show":
                        _, rect, label = msg
                        clear()
                        for w, (x, y, bw, bh) in zip(bars, frame_geometry(rect, sw, sh)):
                            w.geometry(f"{bw}x{bh}+{x}+{y}")
                            w.deiconify()
                            w.lift()
                        if label:
                            text.configure(text=label)
                            tag.update_idletasks()
                            x, y = label_origin(rect, text.winfo_reqheight(), sh)
                            tag.geometry(f"+{x}+{y}")
                            tag.deiconify()
                            tag.lift()
                        if timer[0]:
                            root.after_cancel(timer[0])
                        timer[0] = root.after(HOLD_MS, clear)
            except queue.Empty:
                pass
            root.after(40, pump)

        root.after(40, pump)
        root.mainloop()
        timer[0] = None
        self.windows, bars, tag, text, root = [], None, None, None, None
        import gc

        gc.collect()


class MacOverlay:
    """Draws through the macOS helper process."""

    def __init__(self, helper) -> None:
        self.helper = helper

    def show(self, rect: list[int], label: str = "") -> bool:
        return self.helper.overlay_ok and self.helper.send({"op": "show", "rect": list(rect), "label": label})

    def clear(self) -> None:
        self.helper.send({"op": "clear"})

    def close(self) -> None:
        self.clear()  # the helper itself closes when the agent exits


def make_overlay():
    """The screen overlay for this OS, or None (pointing then shows in the panel only)."""
    if sys.platform == "darwin":
        import mac_helper

        h = mac_helper.shared() or mac_helper.start()
        return MacOverlay(h) if h.overlay_ok else None
    if x11_session():
        o = FrameOverlay()
        return o if o.ok else None
    if sys.platform != "win32":
        return None
    o = TkOverlay()
    return o if o.ok else None
