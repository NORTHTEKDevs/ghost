"""Stop from anywhere: press Esc twice, in any app, to halt a running task.

The control panel's Esc only works while the panel has focus. This adds a
system-wide double-Esc: on Windows through a low-level keyboard hook, on macOS
through a listen-only Quartz event tap in the helper process (mac_helper.py). Key
presses Ghost itself injects (it may send Escape to close a menu) carry the
injected flag and are ignored, so the agent can never stop itself. The hook
only watches for Escape; no other key is read or recorded.

Ghost's own Ctrl+Alt+G emergency stop keeps working alongside this on
Windows. Ghost's macOS engine has no physical stop key, so on a Mac this is it.
"""
from __future__ import annotations

import sys
import threading
import time
from collections.abc import Callable

WINDOW_S = 0.6  # two presses within this many seconds


class DoubleTap:
    """Pure timing logic, testable without a keyboard."""

    def __init__(self, on_double: Callable[[], None], window_s: float = WINDOW_S,
                 clock: Callable[[], float] = time.monotonic):
        self.on_double, self.window_s, self.clock = on_double, window_s, clock
        self._last = None

    def press(self, injected: bool = False) -> bool:
        if injected:
            return False
        now = self.clock()
        if self._last is not None and now - self._last <= self.window_s:
            self._last = None
            self.on_double()
            return True
        self._last = now
        return False


def start_global_stop(session) -> bool:
    """Install the hook. Returns False where it is not supported or not permitted."""
    start_global_stop.last_error = ""

    def fire():
        if session.running.is_set():
            session.interrupt(hard=True)

    tap = DoubleTap(fire)
    if sys.platform == "darwin":
        import mac_helper

        h = mac_helper.shared() or mac_helper.start()
        if not h.stop_ok:
            start_global_stop.last_error = h.error
            return False
        h.on_esc = lambda injected: tap.press(injected=injected)
        if h.error:
            start_global_stop.last_error = h.error
        return True
    if sys.platform != "win32":
        return False
    ready = threading.Event()
    ok = [False]
    err = [0]

    def run():
        import ctypes
        from ctypes import wintypes

        user32, kernel32 = ctypes.windll.user32, ctypes.windll.kernel32
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN, VK_ESCAPE, LLKHF_INJECTED = 13, 0x100, 0x104, 0x1B, 0x10

        class KBD(ctypes.Structure):
            _fields_ = [("vkCode", wintypes.DWORD), ("scanCode", wintypes.DWORD), ("flags", wintypes.DWORD),
                        ("time", wintypes.DWORD), ("dwExtraInfo", ctypes.c_size_t)]

        LRESULT = ctypes.c_ssize_t
        PROC = ctypes.WINFUNCTYPE(LRESULT, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM)
        user32.CallNextHookEx.argtypes = [wintypes.HHOOK, ctypes.c_int, wintypes.WPARAM, wintypes.LPARAM]
        user32.CallNextHookEx.restype = LRESULT
        kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
        kernel32.GetModuleHandleW.restype = wintypes.HMODULE  # 64-bit handle; the default int would truncate it
        user32.SetWindowsHookExW.argtypes = [ctypes.c_int, PROC, wintypes.HINSTANCE, wintypes.DWORD]
        user32.SetWindowsHookExW.restype = wintypes.HHOOK

        @PROC
        def hook(code, wparam, lparam):
            if code == 0 and wparam in (WM_KEYDOWN, WM_SYSKEYDOWN):
                k = ctypes.cast(lparam, ctypes.POINTER(KBD)).contents
                if k.vkCode == VK_ESCAPE:
                    tap.press(injected=bool(k.flags & LLKHF_INJECTED))
            return user32.CallNextHookEx(None, code, wparam, lparam)  # never swallow the key

        h = user32.SetWindowsHookExW(WH_KEYBOARD_LL, hook, kernel32.GetModuleHandleW(None), 0)
        ok[0] = bool(h)
        if not h:
            err[0] = ctypes.get_last_error() or kernel32.GetLastError()
        ready.set()
        if not h:
            return
        msg = wintypes.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            user32.TranslateMessage(ctypes.byref(msg))
            user32.DispatchMessageW(ctypes.byref(msg))

    threading.Thread(target=run, name="ghost-global-stop", daemon=True).start()
    ready.wait(3)
    start_global_stop.last_error = err[0]
    return ok[0]
