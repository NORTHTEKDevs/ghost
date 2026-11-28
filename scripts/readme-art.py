"""Draws the README art: the banner, the measured-claims card, the loop
diagram, the Quick start button, and the demo GIF in the same language (dark
ground with a dot grid, Ghost mint for what is verified, Bahnschrift Bold for
names and numbers, Segoe UI for the words). The panels are drawn at 1200px
and shown at the full column width, so their text stays readable when GitHub
shrinks them to a 400px phone column.

    python scripts/readme-art.py
    # writes assets/banner.png, proof.png, loop.png, quick-start.png and
    # demo-readme.gif (from assets/demo-stacked.gif, built by demo-gif.py)

The numbers on the proof card come from docs/background-mode.md and
docs/benchmarks.md; change them there first.
"""
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont, ImageOps

ROOT = Path(__file__).resolve().parent.parent
BG, BORDER = "#0d1117", "#30363d"
TEXT, MUTED = "#e6edf3", "#8b949e"
GREEN = "#5ce6c0"  # Ghost mint: "verified" in every panel
PRIMER_GREEN = (0x3f, 0xb9, 0x50)  # what demo-gif.py drew the verified lines in
PRIMER_BLUE = (0x58, 0xa6, 0xff)  # and the tool name; white here, so mint is the one accent
W, PAD = 1200, 48  # 48 of 1200 is ~21px at 520, the demo frame's inset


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


def light(size):
    return first_font(["segoeuisl.ttf", "segoeuil.ttf", "DejaVuSans.ttf"], size)


def mono(size):
    return first_font(["consola.ttf", "DejaVuSansMono.ttf"], size)


GRID, DOT = 24, "#222a35"


def textured(w, h):
    """The panel ground: GitHub dark with a faint dot grid, the texture every
    piece of README art shares."""
    im = Image.new("RGB", (w, h), BG)
    d = ImageDraw.Draw(im)
    for y in range(GRID // 2, h, GRID):
        for x in range(GRID // 2, w, GRID):
            d.rectangle((x, y, x + 1, y + 1), fill=DOT)
    return im


def window_mark(d, x0, y0, w, h, col="#2a3340", width=3):
    """A window outline with three title-bar dots: the hidden desktop, Ghost's
    signature mark on every panel."""
    d.rounded_rectangle((x0, y0, x0 + w, y0 + h), radius=max(6, w // 30), outline=col, width=width)
    bar = max(10, h // 7)
    d.line((x0, y0 + bar, x0 + w, y0 + bar), fill=col, width=width)
    r = max(3, bar // 5)
    for k in range(3):
        cx = x0 + w - bar * (k + 1) * 3 // 4 - r
        d.ellipse((cx - r, y0 + bar // 2 - r, cx + r, y0 + bar // 2 + r), outline=col, width=width)


def corner_mark(d, w):
    """The window mark, small, in a panel's top-right corner."""
    window_mark(d, w - PAD - 96, 22, 96, 64, width=2)


def glyph(size):
    """The ghost from assets/icon.png, in white, without its square tile."""
    icon = Image.open(ROOT / "assets/icon.png").convert("RGBA").resize((size, size), Image.LANCZOS)
    mask = Image.new("L", icon.size, 0)
    px, mp = icon.load(), mask.load()
    for y in range(size):
        for x in range(size):
            r, g, b, a = px[x, y]
            # The glyph is the blue part; the tile is near-black.
            mp[x, y] = a if b > 120 and b > r + 40 else 0
    white = Image.new("RGBA", icon.size, TEXT)
    white.putalpha(mask)
    return white.crop(mask.getbbox())


def fit(draw, text, maker, size, width):
    """The largest font from `maker` at or below `size` that fits `width`."""
    while size > 10:
        f = maker(size)
        if draw.textlength(text, font=f) <= width:
            return f
        size -= 2
    return maker(size)


def banner():
    H = 560
    im = textured(W, H)
    d = ImageDraw.Draw(im)
    # The hidden desktop: two offset window outlines in the gutter beside the
    # wordmark, clear of the tagline, where Ghost runs the apps it starts.
    window_mark(d, 820, 34, 300, 168, col="#1d242e")
    window_mark(d, 790, 58, 300, 168, col="#2a3340")
    mark = glyph(190)
    im.paste(mark, (PAD, PAD + 70 - mark.height // 2), mark)
    d.text((PAD + mark.width + 26, PAD + 64), "Ghost", font=display(150), fill=TEXT, anchor="lm")
    lines = ["AI agents use the apps on your computer,", "in the background."]
    f = fit(d, lines[0], light, 62, W - 2 * PAD)
    y = 268
    for line in lines:
        d.text((PAD, y), line, font=f, fill=TEXT)
        y += 76
    d.text((PAD, y + 8), "Every action verified.", font=display(66), fill=GREEN)
    im.save(ROOT / "assets/banner.png", optimize=True)


def proof():
    """The measured claims, one per row: the number, then what it counts in
    Segoe UI Regular (the light cut thins out when a phone shrinks the card).
    Shown at the full column width like the other panels."""
    rows = [
        ("1 in ~2,950", ["keystrokes a person typed during six agent", "runs left their window"]),
        ("0", ["focus losses in a 160-action soak,", "and 0 unverified results"]),
        ("14 of 14", ["benchmark tasks passed, scored by", "re-observing the app"]),
    ]
    NUM, LINE, GAP = 112, 60, 48
    big = display(NUM)
    lf = first_font(["segoeui.ttf", "DejaVuSans.ttf"], 46)
    probe = ImageDraw.Draw(Image.new("RGB", (1, 1)))
    assert max(probe.textlength(l, font=lf) for _, ls in rows for l in ls) <= W - 2 * PAD, "caption too wide"
    row_h = NUM + 18 + LINE * 2
    H = PAD * 2 + row_h * len(rows) + GAP * (len(rows) - 1)
    im = textured(W, H)
    d = ImageDraw.Draw(im)
    top = PAD
    for i, (num, lines) in enumerate(rows):
        if i:
            d.line((PAD, top - GAP // 2, W - PAD, top - GAP // 2), fill=BORDER, width=2)
        d.text((PAD, top), num, font=big, fill=GREEN, anchor="la")
        y = top + NUM + 18
        for line in lines:
            d.text((PAD, y), line, font=lf, fill=TEXT, anchor="la")
            y += LINE
        top += row_h + GAP
    im.save(ROOT / "assets/proof.png", optimize=True)


def demo_art():
    """assets/demo-stacked.gif in the art's language: the step captions re-set
    in the display face, the verified lines in the mint, and the dot grid
    wherever the frame shows bare ground. The captured window's pixels are
    left as Ghost took them."""
    src = Image.open(ROOT / "assets/demo-stacked.gif")
    frames, durations = [], []
    # The step captions demo-gif.py drew into each frame, in frame order
    # (result first). Re-set here in the art's display face.
    captions = ["Approved, off-screen, and verified.",
                "Ghost opens the app on a hidden desktop.",
                "Types the invoice number, in the background.",
                "Clicks Approve and checks it took effect."]
    bgc = tuple(int(BG[i:i + 2], 16) for i in (1, 3, 5))
    mint = tuple(int(GREEN[i:i + 2], 16) for i in (1, 3, 5))
    for i in range(src.n_frames):
        src.seek(i)
        durations.append(src.info.get("duration", 2400))
        f = src.convert("RGB").copy()
        w, h = f.size
        # The window is the only thing light across the whole middle of the
        # frame (the caption is light text on dark, with gaps).
        def window_row(y):
            return all(sum(f.getpixel((x, y))) > 500 for x in range(w * 3 // 10, w * 7 // 10, 8))
        top = next(y for y in range(h) if window_row(y))
        left = next(x for x in range(w) if sum(f.getpixel((x, top + 4))) > 600)
        head = Image.new("RGB", (w, top - 4), BG)
        hd = ImageDraw.Draw(head)
        unit = w / 600  # demo-gif.py's stacked layout is drawn at 600px times --scale
        hf = display(round(30 * unit))
        words, lines, line = captions[i].split(), [], ""
        for word in words:
            trial = f"{line} {word}".strip()
            if hd.textlength(trial, font=hf) <= w - 2 * left:
                line = trial
            else:
                lines.append(line)
                line = word
        lines.append(line)
        step = round(36 * unit)
        ly = (top - 4 - step * len(lines)) // 2 + 2
        for text in lines:
            hd.text((left, ly), text, font=hf, fill=TEXT)
            ly += step
        f.paste(head, (0, 0))
        px = f.load()
        white = tuple(int(TEXT[i:i + 2], 16) for i in (1, 3, 5))
        # Below the window only (the window's own colours are the app's): a
        # pixel that is the ground blended toward Primer green by t becomes the
        # ground blended toward the mint by the same t, and Primer blue toward
        # white.
        for yy in range(top, h):
            for xx in range(w):
                r, g, b = px[xx, yy]
                for src_c, dst_c in ((PRIMER_GREEN, mint), (PRIMER_BLUE, white)):
                    t = (g - bgc[1]) / (src_c[1] - bgc[1])
                    if t <= 0.05 or t > 1.05:
                        continue
                    expect = [bgc[k] + t * (src_c[k] - bgc[k]) for k in range(3)]
                    if all(abs(c - e) <= 10 for c, e in zip((r, g, b), expect)):
                        px[xx, yy] = tuple(round(bgc[k] + t * (dst_c[k] - bgc[k])) for k in range(3))
                        break
        grid = textured(w, h).load()
        for yy in range(h):
            for xx in range(w):
                if px[xx, yy] == bgc:
                    px[xx, yy] = grid[xx, yy]
        frames.append(f)
    # One palette for every frame, so a colour keeps its index across frames.
    sheet = Image.new("RGB", (frames[0].width, sum(f.height for f in frames)))
    y = 0
    for f in frames:
        sheet.paste(f, (0, y))
        y += f.height
    palette = sheet.quantize(colors=255, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE)
    paletted = [f.quantize(palette=palette, dither=Image.Dither.NONE) for f in frames]
    paletted[0].save(ROOT / "assets/demo-readme.gif", save_all=True, append_images=paletted[1:],
                     duration=durations, loop=0, optimize=False)


def cta():
    """The one call to action: a Quick start button in the art palette."""
    w, h = 360, 96
    im = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    d.rounded_rectangle((0, 0, w - 1, h - 1), radius=18, fill=GREEN)
    d.text((w // 2, h // 2 + 2), "Quick start  >", font=display(44), fill=BG, anchor="mm")
    im.save(ROOT / "assets/quick-start.png", optimize=True)


def loop():
    """The look, act, confirm loop from "How an agent uses it", as three
    steps in the same panel language."""
    steps = [("look", "ghost_see"), ("act", "ghost_act"), ("confirm", "verified: true")]
    H = 300
    im = textured(W, H)
    d = ImageDraw.Draw(im)
    gap = 40
    box_w = (W - 2 * PAD - 2 * gap) // 3
    word, code = display(58), mono(38)
    for i, (label, call) in enumerate(steps):
        x = PAD + i * (box_w + gap)
        d.rounded_rectangle((x, 60, x + box_w, H - 60), radius=18, outline=BORDER, width=3)
        d.text((x + box_w // 2, 125), label, font=word, fill=TEXT, anchor="mm")
        d.text((x + box_w // 2, 192), call, font=code, fill=GREEN if i == 2 else TEXT, anchor="mm")
        if i < 2:
            ax = x + box_w + 10
            d.line((ax, H // 2, ax + gap - 22, H // 2), fill=GREEN, width=5)
            d.polygon([(ax + gap - 20, H // 2 - 12), (ax + gap - 4, H // 2), (ax + gap - 20, H // 2 + 12)], fill=GREEN)
    im.save(ROOT / "assets/loop.png", optimize=True)


if __name__ == "__main__":
    banner()
    proof()
    demo_art()
    loop()
    cta()
    print("wrote assets/banner.png, assets/proof.png, assets/demo-readme.gif, assets/loop.png, assets/quick-start.png")
