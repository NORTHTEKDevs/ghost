"""Linux/X11 pointing frame and double-Esc stop, on a real X server (CI runs this under Xvfb)."""
import os
import sys
import threading
import time

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

from overlay import frame_geometry, label_origin  # noqa: E402

live = pytest.mark.skipif(not (sys.platform.startswith("linux") and os.environ.get("DISPLAY")),
                          reason="needs an X server")


def test_frame_surrounds_the_control_without_covering_it():
    bars = frame_geometry([100, 200, 300, 240], 1280, 1024, pad=6, thick=4)
    assert len(bars) == 4
    for x, y, w, h in bars:  # no bar overlaps the control itself
        assert x + w <= 100 or x >= 300 or y + h <= 200 or y >= 240
    xs = [x for x, *_ in bars] + [x + w for x, _, w, _ in bars]
    ys = [y for _, y, *_ in bars] + [y + h for _, y, _, h in bars]
    assert (min(xs), min(ys), max(xs), max(ys)) == (90, 190, 310, 250)


def test_frame_is_clipped_to_the_screen_and_the_label_flips_above_at_the_bottom():
    bars = frame_geometry([0, 0, 50, 20], 1280, 1024)
    assert all(x >= 0 and y >= 0 for x, y, *_ in bars)
    assert label_origin([10, 990, 80, 1010], 30, 1024)[1] < 990
    assert label_origin([10, 100, 80, 120], 30, 1024)[1] > 120


@live
def test_frame_overlay_draws_real_windows_at_the_control():
    pytest.importorskip("tkinter")
    from overlay import FrameOverlay

    o = FrameOverlay()
    assert o.ok
    try:
        o.show([400, 300, 520, 330], "Click Save")
        deadline = time.time() + 5
        while time.time() < deadline and not all(w.winfo_ismapped() for w in o.windows):
            time.sleep(0.05)
        geo = [(w.winfo_rootx(), w.winfo_rooty(), w.winfo_width(), w.winfo_height()) for w in o.windows]
        sw, sh = o.windows[0].winfo_screenwidth(), o.windows[0].winfo_screenheight()
        assert sorted(geo[:4]) == sorted(frame_geometry([400, 300, 520, 330], sw, sh))
        lx, ly, *_ = geo[4]
        assert lx == 400 and ly > 330  # the label sits under the control
        o.clear()
        time.sleep(0.3)
        assert not any(w.winfo_ismapped() for w in o.windows)
    finally:
        o.close()


class FakeSession:
    def __init__(self):
        self.running = threading.Event()
        self.running.set()
        self.stops = 0
        self.acting = False

    def interrupt(self, hard):
        self.stops += 1

    def ghost_is_acting(self):
        return self.acting


def _press_esc(times, gap=0.12):
    from Xlib import X, XK, display
    from Xlib.ext import xtest

    d = display.Display()
    code = d.keysym_to_keycode(XK.string_to_keysym("Escape"))
    for _ in range(times):
        xtest.fake_input(d, X.KeyPress, code)
        xtest.fake_input(d, X.KeyRelease, code)
        d.sync()
        time.sleep(gap)
    d.close()


def _wait(pred, s=3):
    end = time.time() + s
    while time.time() < end and not pred():
        time.sleep(0.05)
    return pred()


@live
def test_double_esc_anywhere_stops_but_not_while_ghost_is_acting(monkeypatch):
    pytest.importorskip("Xlib")
    import hotkey

    monkeypatch.setenv("XDG_SESSION_TYPE", "x11")
    s = FakeSession()
    assert hotkey.start_global_stop(s), hotkey.start_global_stop.last_error
    time.sleep(0.3)
    _press_esc(2)
    assert _wait(lambda: s.stops == 1)
    time.sleep(1)  # let the double-tap window pass
    s.acting = True  # Ghost pressing Esc itself must never stop Ghost
    _press_esc(2)
    time.sleep(0.8)
    assert s.stops == 1
    s.acting = False
    time.sleep(1)
    _press_esc(1)  # a single Esc is just Esc
    time.sleep(0.8)
    assert s.stops == 1


def test_wayland_reports_why_there_is_no_global_stop(monkeypatch):
    import hotkey

    if not sys.platform.startswith("linux"):
        pytest.skip("linux only")
    monkeypatch.setenv("XDG_SESSION_TYPE", "wayland")
    assert hotkey.start_global_stop(FakeSession()) is False
    assert "Wayland" in hotkey.start_global_stop.last_error
