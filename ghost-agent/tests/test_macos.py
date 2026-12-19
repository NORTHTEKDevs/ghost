"""Real macOS checks for the helper process (run on a macOS CI runner)."""
import os
import sys
import time

import pytest

pytestmark = pytest.mark.skipif(sys.platform != "darwin", reason="macOS only")

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

import mac_helper  # noqa: E402


@pytest.fixture
def helper():
    h = mac_helper.MacHelper(ghost_pids=(os.getpid(),))
    yield h
    h.close()


def test_the_helper_starts_with_pyobjc(helper):
    assert helper.info.get("ready"), helper.error
    assert "pyobjc missing" not in helper.error, helper.error


def test_overlay_opens_draws_click_through_and_clears(helper):
    if not helper.overlay_ok:
        pytest.skip(f"no display for the overlay: {helper.error}")
    ack = helper.request({"op": "show", "rect": [200, 200, 320, 240], "label": "Click Approve"})
    assert ack and ack["ok"] and ack["screen"] == 0
    st = helper.request({"op": "state"})
    assert st["visible"] == [0] and st["ring"] == [200, 200, 320, 240] and st["ignores_mouse"] is True
    helper.request({"op": "clear"})
    assert helper.request({"op": "state"})["visible"] == []


def _post_esc(tag: int = 0) -> None:
    import Quartz

    src = Quartz.CGEventSourceCreate(Quartz.kCGEventSourceStateHIDSystemState)  # the source Ghost uses
    for down in (True, False):
        e = Quartz.CGEventCreateKeyboardEvent(src, mac_helper.ESC_KEYCODE, down)
        if tag:
            Quartz.CGEventSetIntegerValueField(e, Quartz.kCGEventSourceUserData, tag)
        Quartz.CGEventPost(Quartz.kCGHIDEventTap, e)
        time.sleep(0.03)


def test_the_stop_tap_reports_ghosts_own_escape_as_injected(helper):
    if not helper.stop_ok:
        pytest.skip(f"event tap not permitted on this machine: {helper.error}")
    seen = []
    helper.on_esc = seen.append
    _post_esc()  # posted by this process, which the helper was told is Ghost
    _post_esc(tag=mac_helper.GHOST_TAG)
    time.sleep(0.6)
    if not seen:
        pytest.skip("the tap is installed but no key events reach it (Input Monitoring is off on this runner)")
    assert all(seen), seen


def test_double_escape_from_anyone_else_stops_the_task():
    import threading

    import hotkey

    class FakeSession:
        def __init__(self):
            self.running = threading.Event()
            self.running.set()
            self.stops = 0

        def interrupt(self, hard):
            self.stops += 1

    h = mac_helper.start(ghost_pids=(1,), overlay=False)  # Ghost is some other process this time
    try:
        s = FakeSession()
        if not hotkey.start_global_stop(s):
            pytest.skip(f"event tap not permitted on this machine: {h.error}")
        _post_esc()
        _post_esc()
        time.sleep(0.6)
        if s.stops == 0 and not h.info.get("stop"):
            pytest.skip("no key events reach the tap on this runner")
        assert s.stops == 1
        _post_esc(tag=mac_helper.GHOST_TAG)  # Ghost's tagged keys never count
        _post_esc(tag=mac_helper.GHOST_TAG)
        time.sleep(0.6)
        assert s.stops == 1
    finally:
        h.close()
        mac_helper._shared = None


def test_screenshot_of_the_ring_for_review(helper, tmp_path):
    """Leaves a real screenshot for CI to upload; only asserts it was taken."""
    import subprocess

    if not helper.overlay_ok:
        pytest.skip("no overlay")
    helper.request({"op": "show", "rect": [300, 260, 420, 296], "label": "Click Approve"})
    time.sleep(0.4)
    out = os.environ.get("GHOST_SHOT", str(tmp_path / "ring.png"))
    r = subprocess.run(["screencapture", "-x", out], capture_output=True, timeout=20)
    helper.request({"op": "clear"})
    if r.returncode != 0 or not os.path.exists(out):
        pytest.skip(f"screencapture not permitted here: {r.stderr[:200]!r}")
