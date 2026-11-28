"""Draws the README art as receipts: every panel is a slip torn off a roll
(warm paper, saw-tooth edges), printed in Consolas line items with dot
leaders, and the one accent is an inked VERIFIED stamp, the thing Ghost hands
back after every action. The hidden desktop, where Ghost runs the apps it
starts, is the dashed window outline around the captured app.

Each panel comes in two cuts: a wide one for the desktop column and a phone
one (640px, larger type, stacked), which the README switches between with
<picture><source media="(max-width: 600px)">.

    python scripts/readme-art.py
    # writes assets/banner*.png, proof*.png, loop*.png, quick-start.png
    python scripts/readme-art.py --capture <dir>
    # also rebuilds assets/demo-readme.gif and demo-readme-phone.gif from a
    # scripts/demo-capture.mjs output directory (steps.json + screenshots)

The numbers on the proof receipt come from docs/background-mode.md and
docs/benchmarks.md; change them there first. The demo frames show only what
the capture returned.
"""
import importlib.util
import json
import random
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
PAPER = (240, 234, 220)
GRAIN = (229, 222, 206)
INK = (28, 30, 33)
FADED = (88, 82, 70)  # 6.5:1 on the paper
RULE = (196, 188, 170)
ACCENT = (12, 122, 95)  # Ghost mint #5ce6c0, darkened to read as ink on paper
KEY = (255, 0, 255)  # outside the torn edge; transparent in the GIFs
W, PW = 1200, 640  # desktop and phone cuts


def first_font(names, size):
    for name in names:
        for base in ("C:/Windows/Fonts/", "/usr/share/fonts/truetype/dejavu/", ""):
            try:
                return ImageFont.truetype(base + name, size)
            except OSError:
                pass
    raise SystemExit(f"none of {names} found")


def display(size):
    f = first_font(["bahnschrift.ttf", "DejaVuSansCondensed-Bold.ttf"], size)
    try:
        f.set_variation_by_name("Bold")
    except (OSError, ValueError, AttributeError):
        pass  # not a variable font: already bold
    return f


def sans(size):
    return first_font(["segoeui.ttf", "DejaVuSans.ttf"], size)


def mono(size):
    return first_font(["consola.ttf", "DejaVuSansMono.ttf"], size)


def mono_bold(size):
    return first_font(["consolab.ttf", "DejaVuSansMono-Bold.ttf"], size)


def receipt(w, h, tooth):
    """A slip of paper torn off the roll: saw-tooth top and bottom edges, a
    faint grain, transparent (RGBA) outside the paper."""
    n = max(1, round(w / (tooth * 2)))
    step = w / n
    pts = [(0, tooth)]
    for i in range(n):
        pts += [(i * step + step / 2, 0), ((i + 1) * step, tooth)]
    pts.append((w, h - 1 - tooth))
    for i in range(n):
        x = w - i * step
        pts += [(x - step / 2, h - 1), (x - step, h - 1 - tooth)]
    mask = Image.new("L", (w, h), 0)
    ImageDraw.Draw(mask).polygon(pts, fill=255)
    im = Image.new("RGBA", (w, h), PAPER + (255,))
    px = im.load()
    rnd = random.Random(w * 7919 + h)
    for _ in range(w * h // 90):
        x, y = rnd.randrange(w), rnd.randrange(h)
        px[x, y] = GRAIN + (255,)
    im.putalpha(mask)
    return im


def stamp(lines, angle=-8):
    """The inked VERIFIED stamp: a double rounded frame and the words in the
    accent, with the uneven coverage a rubber stamp leaves."""
    probe = ImageDraw.Draw(Image.new("L", (1, 1)))
    sizes = [probe.textbbox((0, 0), t, font=f) for t, f in lines]
    tw = max(b[2] - b[0] for b in sizes)
    th = sum(b[3] - b[1] for b in sizes) + 10 * (len(lines) - 1)
    big = max(f.size for _, f in lines)
    pad = big // 2
    w, h = tw + 2 * pad, th + 2 * pad
    im = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    ring = max(3, big // 14)
    d.rounded_rectangle((0, 0, w - 1, h - 1), radius=big // 3, outline=ACCENT, width=ring)
    d.rounded_rectangle((ring * 2, ring * 2, w - 1 - ring * 2, h - 1 - ring * 2), radius=big // 4,
                        outline=ACCENT, width=max(2, ring // 2))
    y = pad
    for (t, f), b in zip(lines, sizes):
        d.text((w // 2, y - b[1]), t, font=f, fill=ACCENT, anchor="ma")
        y += b[3] - b[1] + 10
    px = im.load()
    rnd = random.Random(42)
    for yy in range(h):
        for xx in range(w):
            r, g, b, a = px[xx, yy]
            if a and rnd.random() < 0.16:
                px[xx, yy] = (r, g, b, a * 2 // 5)
    return im.rotate(angle, resample=Image.BICUBIC, expand=True)


def dashed(d, x0, y0, x1, y1, col=RULE, width=2, dash=10, gap=8):
    """A straight dashed line (horizontal or vertical)."""
    if y0 == y1:
        x = x0
        while x < x1:
            d.line((x, y0, min(x + dash, x1), y0), fill=col, width=width)
            x += dash + gap
    else:
        y = y0
        while y < y1:
            d.line((x0, y, x0, min(y + dash, y1)), fill=col, width=width)
            y += dash + gap


def hidden_desktop(d, x0, y0, x1, y1, bar, label_font):
    """The hidden desktop: a dashed window outline, drawn rather than shown,
    because nobody sees it."""
    for a, b, c, e in ((x0, y0, x1, y0), (x0, y1, x1, y1), (x0, y0, x0, y1), (x1, y0, x1, y1),
                       (x0, y0 + bar, x1, y0 + bar)):
        dashed(d, a, b, c, e, col=FADED, width=2, dash=12, gap=8)
    d.text((x0 + 16, y0 + bar // 2), "Ghost's hidden desktop: not on your screen", font=label_font,
           fill=FADED, anchor="lm")


def leader(d, x0, x1, y, key, value, f, vcol=INK):
    """One receipt line: key on the left, value on the right, dots between."""
    d.text((x0, y), key, font=f, fill=INK)
    d.text((x1, y), value, font=f, fill=vcol, anchor="ra")
    left = x0 + d.textlength(key, font=f) + f.size * 0.4
    right = x1 - d.textlength(value, font=f) - f.size * 0.4
    dot = d.textlength(".", font=f)
    x = left
    while x + dot <= right:
        d.text((x, y), ".", font=f, fill=RULE)
        x += dot * 1.6


def check(d, x, y, s, width):
    """The accent tick that marks a verified line."""
    d.line([(x, y + s * 0.55), (x + s * 0.38, y + s * 0.9), (x + s, y + s * 0.1)], fill=ACCENT,
           width=width, joint="curve")


def glyph(size, col=INK):
    """The ghost from assets/icon.png, in ink, without its square tile."""
    icon = Image.open(ROOT / "assets/icon.png").convert("RGBA").resize((size, size), Image.LANCZOS)
    mask = Image.new("L", icon.size, 0)
    px, mp = icon.load(), mask.load()
    for y in range(size):
        for x in range(size):
            r, g, b, a = px[x, y]
            mp[x, y] = a if b > 120 and b > r + 40 else 0  # the glyph is the blue part
    ink = Image.new("RGBA", icon.size, col + (255,))
    ink.putalpha(mask)
    return ink.crop(mask.getbbox())


def wrap(d, text, f, width):
    lines, line = [], ""
    for word in text.split(" "):  # a no-break space keeps "0 unverified" together
        trial = f"{line} {word}".strip()
        if line and d.textlength(trial, font=f) > width:
            lines.append(line)
            line = word
        else:
            line = trial
    return lines + [line]


def save(im, name):
    im.save(ROOT / "assets" / name, optimize=True)
    return name


# ---------------------------------------------------------------- banner

def banner():
    H, PAD = 500, 64
    im = receipt(W, H, 12)
    d = ImageDraw.Draw(im)
    mark = glyph(118)
    im.alpha_composite(mark, (PAD, 62))
    d.text((PAD + mark.width + 24, 62 + mark.height // 2 + 4), "Ghost", font=display(124), fill=INK, anchor="lm")
    f = sans(46)
    y = 212
    for line in ["AI agents use the apps on your computer,", "in the background."]:
        d.text((PAD, y), line, font=f, fill=INK)
        y += 60
    # The stamp is kept for the demo's result frame, where it is earned.
    d.text((PAD, y + 12), "Every action verified.", font=display(58), fill=ACCENT)
    dashed(d, PAD, H - 82, W - PAD, H - 82)
    d.text((PAD, H - 56), "ships as: MCP server / CLI / REST API", font=mono(26), fill=FADED, anchor="lm")
    d.text((W - PAD, H - 56), "runs on: Windows / Linux", font=mono(26), fill=FADED, anchor="rm")
    out = [save(im, "banner.png")]

    H, PAD = 540, 40
    im = receipt(PW, H, 10)
    d = ImageDraw.Draw(im)
    mark = glyph(84)
    im.alpha_composite(mark, (PAD, 44))
    d.text((PAD + mark.width + 18, 44 + mark.height // 2 + 3), "Ghost", font=display(92), fill=INK, anchor="lm")
    f = sans(42)
    y = 162
    for line in ["AI agents use the apps", "on your computer,", "in the background."]:
        d.text((PAD, y), line, font=f, fill=INK)
        y += 54
    d.text((PAD, y + 10), "Every action verified.", font=display(52), fill=ACCENT)
    dashed(d, PAD, H - 104, PW - PAD, H - 104)
    d.text((PAD, H - 76), "ships as: MCP / CLI / REST API", font=mono(24), fill=FADED, anchor="lm")
    d.text((PAD, H - 42), "runs on: Windows / Linux", font=mono(24), fill=FADED, anchor="lm")
    out.append(save(im, "banner-phone.png"))
    return out


# ---------------------------------------------------------------- proof

CLAIMS = [
    ("1 in ~2,950", "keystrokes a person typed during six agent runs left their window"),
    ("0", "focus losses in a 160-action soak"),
    ("0", "unverified results in that soak"),
    ("14 of 14", "benchmark tasks passed, scored by re-observing the app"),
]


def proof():
    PAD = 64
    num_f, txt_f, small = display(76), sans(32), mono(24)
    probe = ImageDraw.Draw(Image.new("RGB", (1, 1)))
    num_w = max(probe.textlength(n, font=num_f) for n, _ in CLAIMS)
    tick = 40
    text_w = W - 2 * PAD - tick - 28 - num_w - 48
    wrapped = [wrap(probe, t, txt_f, text_w) for _, t in CLAIMS]
    ROW = 132
    H = 120 + ROW * len(CLAIMS) + 96
    im = receipt(W, H, 12)
    d = ImageDraw.Draw(im)
    d.text((PAD, 58), "MEASURED, NOT CLAIMED", font=mono_bold(26), fill=INK, anchor="lm")
    d.text((W - PAD, 58), f"{len(CLAIMS)} lines", font=small, fill=FADED, anchor="rm")
    dashed(d, PAD, 92, W - PAD, 92)
    y = 120
    for i, ((num, _), lines) in enumerate(zip(CLAIMS, wrapped)):
        mid = y + ROW // 2
        check(d, PAD, mid - tick // 2, tick, 6)
        ty = mid - 21 * len(lines)
        for line in lines:
            d.text((PAD + tick + 28, ty), line, font=txt_f, fill=INK)
            ty += 42
        d.text((W - PAD, mid), num, font=num_f, fill=INK, anchor="rm")
        y += ROW
        if i < len(CLAIMS) - 1:
            dashed(d, PAD + tick + 28, y, W - PAD, y, dash=3, gap=7)
    dashed(d, PAD, y + 14, W - PAD, y + 14)
    d.text((PAD, y + 50), "check it on your machine: ghost verify", font=small, fill=FADED, anchor="lm")
    out = [save(im, "proof.png")]

    PAD = 40
    num_f, txt_f, small = display(72), sans(34), mono(24)
    text_w = PW - 2 * PAD
    wrapped = [wrap(probe, t, txt_f, text_w) for _, t in CLAIMS]
    rows = [84 + 44 * len(ls) + 40 for ls in wrapped]
    H = 112 + sum(rows) + 84
    im = receipt(PW, H, 10)
    d = ImageDraw.Draw(im)
    d.text((PAD, 50), "MEASURED, NOT CLAIMED", font=mono_bold(26), fill=INK, anchor="lm")
    dashed(d, PAD, 82, PW - PAD, 82)
    y = 112
    for i, ((num, _), lines) in enumerate(zip(CLAIMS, wrapped)):
        check(d, PAD, y + 14, 36, 6)
        d.text((PAD + 56, y + 34), num, font=num_f, fill=INK, anchor="lm")
        ty = y + 84
        for line in lines:
            d.text((PAD, ty), line, font=txt_f, fill=INK)
            ty += 44
        y += rows[i]
        if i < len(CLAIMS) - 1:
            dashed(d, PAD, y - 20, PW - PAD, y - 20, dash=3, gap=7)
    dashed(d, PAD, y, PW - PAD, y)
    d.text((PAD, y + 38), "check it: ghost verify", font=small, fill=FADED, anchor="lm")
    out.append(save(im, "proof-phone.png"))
    return out


# ---------------------------------------------------------------- loop

LOOP = [("look", "ghost_see", "every control: name, role, state"),
        ("act", "ghost_act", "clicks and types in the background"),
        ("confirm", "verified: true", "only when the change shows")]


def loop_arrow(d, x, y_top, y_bot, width):
    """The return line from confirm back to look: the loop."""
    d.line((x + 18, y_bot, x, y_bot, x, y_top, x + 18, y_top), fill=ACCENT, width=width, joint="curve")
    d.polygon([(x + 16, y_top - 9), (x + 30, y_top), (x + 16, y_top + 9)], fill=ACCENT)


def loop():
    PAD = 64
    word_f, call_f, note_f = display(52), mono(34), sans(30)
    ROW = 96
    H = 120 + ROW * 3 + 40
    im = receipt(W, H, 12)
    d = ImageDraw.Draw(im)
    d.text((PAD, 58), "THE LOOP", font=mono_bold(26), fill=INK, anchor="lm")
    d.text((W - PAD, 58), "every call", font=mono(24), fill=FADED, anchor="rm")
    dashed(d, PAD, 92, W - PAD, 92)
    y = 120
    mids = []
    for i, (word, call, note) in enumerate(LOOP):
        mid = y + ROW // 2
        mids.append(mid)
        d.text((PAD + 48, mid), word, font=word_f, fill=INK, anchor="lm")
        d.text((PAD + 300, mid), call, font=call_f, fill=ACCENT if i == 2 else INK, anchor="lm")
        d.text((W - PAD, mid), note, font=note_f, fill=FADED, anchor="rm")
        y += ROW
        if i < 2:
            dashed(d, PAD + 48, y, W - PAD, y, dash=3, gap=7)
    loop_arrow(d, PAD, mids[0], mids[2], 5)
    out = [save(im, "loop.png")]

    PAD = 40
    word_f, call_f, note_f = display(52), mono(32), sans(30)
    ROW = 150
    H = 112 + ROW * 3 + 30
    im = receipt(PW, H, 10)
    d = ImageDraw.Draw(im)
    d.text((PAD, 50), "THE LOOP", font=mono_bold(26), fill=INK, anchor="lm")
    dashed(d, PAD, 82, PW - PAD, 82)
    y = 112
    tops = []
    for i, (word, call, note) in enumerate(LOOP):
        tops.append(y + 34)
        d.text((PAD + 44, y + 34), word, font=word_f, fill=INK, anchor="lm")
        d.text((PW - PAD, y + 36), call, font=call_f, fill=ACCENT if i == 2 else INK, anchor="rm")
        d.text((PAD + 44, y + 92), note, font=note_f, fill=FADED, anchor="lm")
        y += ROW
        if i < 2:
            dashed(d, PAD + 44, y - 14, PW - PAD, y - 14, dash=3, gap=7)
    loop_arrow(d, PAD, tops[0], tops[2], 5)
    out.append(save(im, "loop-phone.png"))
    return out


# ---------------------------------------------------------------- safety

def keycaps(d, x, y, keys, f, gap=10):
    """Keys drawn as keycaps on one baseline; returns the x after the last."""
    for i, key in enumerate(keys):
        w = d.textlength(key, font=f) + f.size
        h = f.size * 1.5
        d.rounded_rectangle((x, y - h / 2, x + w, y + h / 2), radius=f.size // 4, outline=INK, width=2)
        d.line((x + 4, y + h / 2 + 2, x + w - 4, y + h / 2 + 2), fill=RULE, width=3)
        d.text((x + w / 2, y), key, font=f, fill=INK, anchor="mm")
        x += w
        if i < len(keys) - 1:
            d.text((x + gap, y), "+", font=f, fill=FADED, anchor="lm")
            x += gap * 2 + d.textlength("+", font=f)
    return x


SAFETY = [("stop", ["Ctrl", "Alt", "G"], None, "every acting call, everywhere"),
          ("resume", None, "ghost reset", "only you; an agent's reset is refused"),
          ("your mouse", None, "locked", "agents stay in the background")]


def safety():
    PAD = 64
    word_f, key_f, code_f, note_f = display(48), mono_bold(28), mono(32), sans(26)
    ROW = 92
    H = 120 + ROW * 3 + 40
    im = receipt(W, H, 12)
    d = ImageDraw.Draw(im)
    d.text((PAD, 58), "YOU KEEP CONTROL", font=mono_bold(26), fill=INK, anchor="lm")
    d.text((W - PAD, 58), "3 lines", font=mono(24), fill=FADED, anchor="rm")
    dashed(d, PAD, 92, W - PAD, 92)
    y = 120
    for i, (word, keys, code, note) in enumerate(SAFETY):
        mid = y + ROW // 2
        d.text((PAD, mid), word, font=word_f, fill=INK, anchor="lm")
        if keys:
            end = keycaps(d, PAD + 310, mid, keys, key_f)
        else:
            d.text((PAD + 310, mid), code, font=code_f, fill=ACCENT if code == "locked" else INK, anchor="lm")
            end = PAD + 310 + d.textlength(code, font=code_f)
        assert W - PAD - d.textlength(note, font=note_f) > end + 40, "note would hit the keys"
        d.text((W - PAD, mid), note, font=note_f, fill=FADED, anchor="rm")
        y += ROW
        if i < 2:
            dashed(d, PAD, y, W - PAD, y, dash=3, gap=7)
    out = [save(im, "safety.png")]

    PAD = 40
    word_f, key_f, code_f, note_f = display(48), mono_bold(28), mono(32), sans(30)
    probe = ImageDraw.Draw(Image.new("RGB", (1, 1)))
    notes = [wrap(probe, n, note_f, PW - 2 * PAD) for *_, n in SAFETY]
    rows = [82 + 38 * len(n) + 34 for n in notes]
    H = 112 + sum(rows) + 20
    im = receipt(PW, H, 10)
    d = ImageDraw.Draw(im)
    d.text((PAD, 50), "YOU KEEP CONTROL", font=mono_bold(26), fill=INK, anchor="lm")
    dashed(d, PAD, 82, PW - PAD, 82)
    y = 112
    for i, (word, keys, code, note) in enumerate(SAFETY):
        d.text((PAD, y + 34), word, font=word_f, fill=INK, anchor="lm")
        if keys:
            x = PW - PAD - sum(d.textlength(k, font=key_f) + key_f.size for k in keys)                 - (len(keys) - 1) * (20 + d.textlength("+", font=key_f))
            keycaps(d, x, y + 36, keys, key_f)
        else:
            d.text((PW - PAD, y + 36), code, font=code_f, fill=ACCENT if code == "locked" else INK, anchor="rm")
        for j, line in enumerate(notes[i]):
            d.text((PAD, y + 70 + j * 38), line, font=note_f, fill=FADED)
        y += rows[i]
        if i < 2:
            dashed(d, PAD, y - 16, PW - PAD, y - 16, dash=3, gap=7)
    out.append(save(im, "safety-phone.png"))
    return out


# ---------------------------------------------------------------- button

def cta():
    w, h = 360, 96
    im = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    d.rounded_rectangle((0, 0, w - 1, h - 1), radius=18, fill=ACCENT)
    d.text((w // 2, h // 2 + 2), "Quick start  >", font=display(44), fill=PAPER, anchor="mm")
    return [save(im, "quick-start.png")]


# ---------------------------------------------------------------- demo

def load_demo_gif():
    """scripts/demo-gif.py, for the response fields it prints per tool."""
    spec = importlib.util.spec_from_file_location("demo_gif", ROOT / "scripts/demo-gif.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def summary(call):
    """What the agent asked for, in one receipt line."""
    a = call["args"]
    if call["name"] == "ghost_window":
        return "launch InvoiceApproval.exe"
    if call["name"] == "ghost_assert":
        return f'{a["name"]} = "{a["text"]}"'
    if a.get("action") == "type":
        return f'type "{a["text_input"]}"'
    return f'{a["action"]} {a["name"]}'


def demo_frame(cut, fmt, step, index, total, shot, fields, audit, height=None):
    """One demo frame on a receipt. Returns (image, height it needs)."""
    wide = cut == "wide"
    w, PAD, tooth = (W, 64, 12) if wide else (PW, 40, 10)
    rule_y = 92 if wide else 82
    cap_f = display(44 if wide else 38)
    lab_f = mono(20 if wide else 22)
    call_f, line_f = mono_bold(30), mono(24 if wide else 26)
    probe = ImageDraw.Draw(Image.new("RGB", (1, 1)))
    cap = wrap(probe, step["label"], cap_f, w - 2 * PAD)
    cap_h = rule_y + 22 + len(cap) * (cap_f.size + 10) + 16
    bar, inset = 40, 16
    if wide:
        sw = 640
        sh = round(shot.height * sw / shot.width)
        fx0, fy0 = PAD, cap_h
        fx1, fy1 = fx0 + sw + 2 * inset, fy0 + bar + sh + 2 * inset
        cx0, cx1, cy = fx1 + 40, w - PAD, fy0 + 6
    else:
        sw = w - 2 * PAD - 2 * inset
        sh = round(shot.height * sw / shot.width)
        fx0, fy0 = PAD, cap_h
        fx1, fy1 = w - PAD, fy0 + bar + sh + 2 * inset
        cx0, cx1, cy = PAD, w - PAD, fy1 + 30
    lines = [(k, fmt(v), v is True or v == "hidden") for k, v in fields]
    if audit is not None:
        lines.append(("your foreground", f"{audit} changes", audit == 0))
    pitch = line_f.size + 16
    body_bottom = cy + 44 + line_f.size + 22 + len(lines) * pitch
    seal = None
    if audit is not None:
        seal = stamp([("VERIFIED", display(56 if wide else 48))], angle=-7)
        if wide:
            body_bottom += seal.height + 10
    need = max(fy1, body_bottom) + 44
    im = receipt(w, height or need, tooth)
    d = ImageDraw.Draw(im)
    # The card header every receipt shares: a mono label over a dashed rule.
    mid = (rule_y + 14) // 2
    d.text((PAD, mid), "RECORDED RUN", font=mono_bold(26), fill=INK, anchor="lm")
    d.text((w - PAD, mid), f"step {index + 1} of {total}", font=mono(24), fill=FADED, anchor="rm")
    dashed(d, PAD, rule_y, w - PAD, rule_y)
    y = rule_y + 22
    for line in cap:
        d.text((PAD, y), line, font=cap_f, fill=INK)
        y += cap_f.size + 10
    hidden_desktop(d, fx0, fy0, fx1, fy1, bar, lab_f)
    im.paste(shot.resize((sw, sh), Image.LANCZOS), (fx0 + inset, fy0 + bar + inset))
    d.text((cx0, cy), step["call"]["name"], font=call_f, fill=INK)
    yy = cy + 42
    d.text((cx0, yy), summary(step["call"]), font=line_f, fill=FADED)
    yy += line_f.size + 22
    for key, text, ok in lines:
        leader(d, cx0, cx1, yy, key, text, line_f, vcol=ACCENT if ok else INK)
        yy += pitch
    if seal is not None and wide:
        # Bottom of the result column, level with the window's lower edge.
        im.alpha_composite(seal, (cx1 - seal.width + 8, max(yy + 4, fy1 - seal.height + 6)))
    elif seal is not None:
        # Beside the call name, clear of the window and the result lines.
        im.alpha_composite(seal, (cx1 - seal.width + 8, cy - 16))
    return im, need


def demo(capture):
    dg = load_demo_gif()
    data = json.loads((Path(capture) / "steps.json").read_text(encoding="utf-8"))
    steps = data["steps"]
    audit = data["stats"]["interference_audit"]["synthetic_foreground_changes"]
    shots = [Image.open(Path(capture) / s["png"]).convert("RGB") for s in steps]
    last = len(steps) - 1
    order = [last] + list(range(last))  # the result first
    out = []
    for cut, name in (("wide", "demo-readme.gif"), ("phone", "demo-readme-phone.gif")):
        args = [(steps[i], i, len(steps), shots[i],
                 dg.response_lines(steps[i]["call"]["name"], steps[i]["response"]),
                 audit if i == last else None) for i in order]
        height = max(demo_frame(cut, dg.fmt, *a)[1] for a in args)
        frames = []
        for a in args:
            rgba = demo_frame(cut, dg.fmt, *a, height=height)[0]
            flat = Image.new("RGB", rgba.size, KEY)
            flat.paste(rgba, mask=rgba.getchannel("A").point(lambda v: 255 if v > 127 else 0))
            frames.append(flat)
        durations = [4200 if i == last else 2400 for i in order]
        # One palette for every frame, so a colour (and the transparent key)
        # keeps its index across frames.
        sheet = Image.new("RGB", (frames[0].width, sum(f.height for f in frames)))
        y = 0
        for f in frames:
            sheet.paste(f, (0, y))
            y += f.height
        pal = sheet.quantize(colors=255, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE)
        colors = pal.getpalette()[:255 * 3]
        idx = next((i for i in range(255) if tuple(colors[3 * i:3 * i + 3]) == KEY), None)
        assert idx is not None, "transparent key lost in the palette"
        paletted = [f.quantize(palette=pal, dither=Image.Dither.NONE) for f in frames]
        paletted[0].save(ROOT / "assets" / name, save_all=True, append_images=paletted[1:],
                         duration=durations, loop=0, optimize=False, transparency=idx, disposal=2)
        out.append(name)
    return out


if __name__ == "__main__":
    written = banner() + proof() + loop() + safety() + cta()
    if "--capture" in sys.argv:
        written += demo(sys.argv[sys.argv.index("--capture") + 1])
    print("wrote", ", ".join("assets/" + n for n in written))
