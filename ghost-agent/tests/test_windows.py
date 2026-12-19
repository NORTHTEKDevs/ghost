"""Real Windows checks for the overlay and the global stop (run on a Windows CI runner)."""
import os
import sys
import threading
import time

import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="Windows only")


def test_overlay_opens_draws_and_clears():
    from overlay import make_overlay

    o = make_overlay()
    assert o is not None, "Tk overlay failed to start"
    assert o.show([200, 200, 320, 240], "Click Approve") is True
    time.sleep(0.5)
    o.clear()
    time.sleep(0.2)
    o.close()


class FakeSession:
    def __init__(self):
        self.running = threading.Event()
        self.running.set()
        self.stops = 0

    def interrupt(self, hard):
        self.stops += 1


def _send_esc(times):
    import ctypes

    user32 = ctypes.windll.user32
    for _ in range(times):
        user32.keybd_event(0x1B, 0, 0, 0)
        user32.keybd_event(0x1B, 0, 2, 0)
        time.sleep(0.05)


def test_global_stop_installs_and_ignores_injected_escape():
    from hotkey import start_global_stop

    s = FakeSession()
    assert start_global_stop(s) is True, f"hook not installed, error {start_global_stop.last_error}"
    _send_esc(2)  # synthetic keys carry LLKHF_INJECTED, like the ones Ghost sends
    time.sleep(0.5)
    assert s.stops == 0
