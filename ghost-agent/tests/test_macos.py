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
