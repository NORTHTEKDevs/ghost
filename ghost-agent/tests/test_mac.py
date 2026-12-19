"""macOS support that can be checked on any OS: coordinates, the helper protocol, the prompt."""
import os
import sys
import textwrap

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
sys.path.insert(0, HERE)

import mac_helper  # noqa: E402
from controller import ScriptedBrain, system_prompt  # noqa: E402
from hotkey import DoubleTap  # noqa: E402
from overlay import MacOverlay  # noqa: E402
from test_agent import ghost, make  # noqa: E402,F401

MAIN = (0.0, 0.0, 1512.0, 982.0)  # Cocoa frame of a 14-inch MacBook display, in points


def test_rects_map_from_ghost_points_to_the_display():
    assert mac_helper.view_rect([100, 200, 180, 230], MAIN, 982) == (100, 200, 180, 230)
    # a second display above the main one: Cocoa y = 982, Ghost's y = -1080
    above = (0.0, 982.0, 1920.0, 1080.0)
    assert mac_helper.view_rect([10, -1000, 50, -980], above, 982) == (10, 80, 50, 100)
    # one to the left, bottoms aligned
    left = (-1920.0, 0.0, 1920.0, 1080.0)
    assert mac_helper.view_rect([-1900, 0, -1800, 40], left, 982) == (20, 98, 120, 138)


def test_the_ring_goes_to_the_display_holding_the_control():
    frames = [MAIN, (1512.0, 0.0, 1920.0, 1080.0)]
    assert mac_helper.pick_screen([100, 100, 200, 140], frames, 982) == 0
    assert mac_helper.pick_screen([1600, 100, 1700, 140], frames, 982) == 1
    assert mac_helper.pick_screen([-5000, 0, -4990, 10], frames, 982) == 0  # nowhere: main display


FAKE = textwrap.dedent('''
    import json, sys
    print(json.dumps({"ready": True, "overlay": True, "stop": True, "error": "", "argv": sys.argv[1:]}), flush=True)
    for line in sys.stdin:
        m = json.loads(line)
        if m["op"] == "show":
            print(json.dumps({"ack": "show", "ok": True, "screen": 0, "rect": m["rect"], "label": m["label"]}), flush=True)
        elif m["op"] == "esc":  # test hook: pretend keys were pressed
            for inj in m["injected"]:
                print(json.dumps({"event": "esc", "injected": inj}), flush=True)
            print(json.dumps({"ack": "esc"}), flush=True)
        elif m["op"] == "quit":
            break
''')


def _fake(tmp_path, **kw):
    path = tmp_path / "fake_helper.py"
    path.write_text(FAKE)
    return mac_helper.MacHelper(cmd=[sys.executable, str(path)], **kw)


def test_the_helper_client_starts_draws_and_relays_escape(tmp_path):
    h = _fake(tmp_path, ghost_pids=(4242,), stop=True, overlay=True)
    try:
        assert h.overlay_ok and h.stop_ok
        assert h.info["argv"][:2] == ["--ghost-pids", "4242"]
        ack = h.request({"op": "show", "rect": [1, 2, 3, 4], "label": "Click Approve"})
        assert ack["ok"] and ack["label"] == "Click Approve"
        assert MacOverlay(h).show([1, 2, 3, 4], "x") is True

        stops = []
        tap = DoubleTap(lambda: stops.append(1))
        h.on_esc = lambda injected: tap.press(injected=injected)
        h.request({"op": "esc", "injected": [True, True]})  # Ghost's own keys
        assert stops == []
        h.request({"op": "esc", "injected": [False, False]})  # the human, twice
        assert stops == [1]
    finally:
        h.close()
    assert h.proc.poll() is not None


def test_turning_features_off_reaches_the_helper(tmp_path):
    h = _fake(tmp_path, stop=False, overlay=False, prompt=True)
    try:
        assert {"--no-stop", "--no-overlay", "--prompt"} <= set(h.info["argv"])
    finally:
        h.close()


def test_off_a_mac_the_real_helper_says_so_and_nothing_breaks():
    if sys.platform == "darwin":
        return
    h = mac_helper.MacHelper()
    try:
        assert not h.overlay_ok and not h.stop_ok and h.error == "not macOS"
        assert MacOverlay(h).show([0, 0, 1, 1]) is False
    finally:
        h.close()


def test_a_helper_that_never_starts_is_reported_not_raised():
    h = mac_helper.MacHelper(cmd=["/nonexistent/ghost-helper"], timeout=1)
    assert not h.overlay_ok and "could not start" in h.error
    assert h.send({"op": "clear"}) is False


def test_on_a_mac_the_model_is_told_cmd_not_ctrl(ghost):
    s, _, _, _ = make(ghost, ScriptedBrain([]), platform="darwin")
    text = s.system[0]["text"]
    assert "Cmd+C" in text and "no hidden desktop on macOS" in text
    assert "start on Ghost's hidden desktop" not in text
    win = system_prompt("win32")
    assert "start on Ghost's hidden desktop" in win and "Cmd+C" not in win and "{launch_note}" not in win
