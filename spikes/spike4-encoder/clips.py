"""Deterministic synthetic clips for Spike 4.

Each generator returns (meta, frames) where frames is a list of
(pts_seconds, PIL.Image RGB). Seeded; identical on every run.
"""
import math
import random

from PIL import Image, ImageDraw, ImageFont

W, H = 800, 450
MONO = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
MONO_B = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf"
SANS = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
SANS_B = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"


def font(path, size):
    return ImageFont.truetype(path, size)


CODE = [
    ("$ cargo test --workspace", "#e6edf3"),
    ("   Compiling croploop-core v0.1.0", "#8b949e"),
    ("   Compiling croploop-capture v0.1.0", "#8b949e"),
    ("    Finished test [unoptimized] in 4.21s", "#8b949e"),
    ("", "#e6edf3"),
    ("running 14 tests", "#e6edf3"),
    ("test timing::quantize_strictly_increasing ... ok", "#3fb950"),
    ("test timing::min_delay_two_cs ... ok", "#3fb950"),
    ("test spool::crash_recovers_last_chunk ... ok", "#3fb950"),
    ("test encode::coalesces_identical_frames ... ok", "#3fb950"),
    ("", "#e6edf3"),
    ("test result: ok. 14 passed; 0 failed", "#3fb950"),
    ("", "#e6edf3"),
    ("$ git commit -m 'spike4: encoder benchmark'", "#e6edf3"),
    ("[main 9f31c2a] spike4: encoder benchmark", "#8b949e"),
    (" 6 files changed, 812 insertions(+)", "#8b949e"),
    ("", "#e6edf3"),
    ("$ ./croploop --region 800x450 --fps 10", "#e6edf3"),
    ("recording... press Ctrl+Alt+Shift+S to stop", "#d29922"),
]


def terminal_clip():
    """800x450@10fps 30s: typing bursts, output, cursor blink, idle gaps."""
    rng = random.Random(42)
    fps, dur = 10, 30.0
    n = int(fps * dur)
    # Schedule: each line typed over time, then pause.
    events = []  # (start_t, line_idx, chars_per_sec or None=instant)
    t = 0.5
    for i, (text, _c) in enumerate(CODE):
        if text.startswith("$"):
            cps = rng.uniform(14, 22)
            events.append((t, i, cps))
            t += len(text) / cps + rng.uniform(0.6, 1.4)
        elif text == "":
            events.append((t, i, None))
            t += 0.3
        else:
            events.append((t, i, None))
            t += rng.uniform(0.25, 0.7)
    f = font(MONO, 15)
    fb = font(MONO_B, 15)
    frames = []
    for k in range(n):
        t = k / fps
        img = Image.new("RGB", (W, H), (13, 17, 23))
        d = ImageDraw.Draw(img)
        d.rectangle([0, 0, W, 34], fill=(22, 27, 34))
        for i, c in enumerate([(255, 95, 86), (255, 189, 46), (39, 201, 63)]):
            d.ellipse([14 + i * 22, 11, 26 + i * 22, 23], fill=c)
        d.text((90, 9), "aa@dev: ~/croploop", font=font(SANS, 13),
               fill=(139, 148, 158))
        y = 48
        cursor = None
        for (start, idx, cps) in events:
            if t < start:
                break
            text, color = CODE[idx]
            shown = text
            if cps:
                shown = text[:max(0, int((t - start) * cps))]
            d.text((18, y), shown, font=fb if text.startswith("$") else f,
                   fill=color)
            cursor = (18 + d.textlength(shown, font=f) + 2, y)
            y += 21
        # prompt cursor after last line once typing done / during pauses
        if cursor and int(t / 0.53) % 2 == 0:
            d.rectangle([cursor[0], cursor[1] + 2, cursor[0] + 9,
                         cursor[1] + 19], fill=(230, 237, 243))
        frames.append((t, img))
    return {"name": "terminal", "fps": fps, "duration_s": dur,
            "width": W, "height": H}, frames


def _photo(w, h, seed):
    """Photo-like image: smooth gradient + soft blobs + grain."""
    rng = random.Random(seed)
    small = Image.new("RGB", (w // 16, h // 16))
    px = small.load()
    for yy in range(h // 16):
        for xx in range(w // 16):
            px[xx, yy] = (int(60 + 140 * xx / (w // 16)),
                          int(90 + 90 * math.sin(xx / 5 + seed)),
                          int(160 - 100 * yy / (h // 16)))
    img = small.resize((w, h), Image.BICUBIC)
    d = ImageDraw.Draw(img, "RGBA")
    for _ in range(14):
        x, y = rng.uniform(0, w), rng.uniform(0, h)
        r = rng.uniform(20, 90)
        d.ellipse([x - r, y - r, x + r, y + r],
                  fill=(rng.randint(0, 255), rng.randint(0, 255),
                        rng.randint(0, 255), 60))
    return img


def docs_clip():
    """800x450@10fps 30s: docs page scrolling with pauses, images, code."""
    fps, dur = 10, 30.0
    n = int(fps * dur)
    page_h = 2600
    page = Image.new("RGB", (W, page_h), (255, 255, 255))
    d = ImageDraw.Draw(page)
    d.rectangle([0, 0, 190, page_h], fill=(246, 248, 250))
    for i, item in enumerate(["Getting started", "Recording", "Hotkeys",
                              "Quality presets", "Wayland notes",
                              "Troubleshooting", "FAQ"]):
        d.text((22, 70 + i * 34), item, font=font(SANS, 14),
               fill=(31, 35, 40) if i == 1 else (101, 109, 118))
    x = 225
    y = 40
    d.text((x, y), "Recording a GIF", font=font(SANS_B, 30),
           fill=(31, 35, 40))
    y += 58
    paras = [
        "Place the frame over the region you want to capture, then press",
        "Record. CropLoop records to a local spool and encodes the GIF",
        "when you stop, so capture never competes with the encoder.",
        "",
        "The frame is click-through: you can keep using the app under it",
        "while recording, and move the frame to follow the action.",
    ]
    for p in paras:
        d.text((x, y), p, font=font(SANS, 15), fill=(31, 35, 40))
        y += 24
    y += 14
    page.paste(_photo(520, 260, 7), (x, y))
    d.text((x, y + 268), "The capture frame over a terminal window.",
           font=font(SANS, 12), fill=(101, 109, 118))
    y += 310
    d.text((x, y), "Hotkeys", font=font(SANS_B, 22), fill=(31, 35, 40))
    y += 40
    for p in ["Ctrl+Alt+Shift+P pauses or resumes; Ctrl+Alt+Shift+S stops",
              "and saves. On Wayland the desktop decides the actual keys",
              "through the GlobalShortcuts portal; CropLoop shows the",
              "bound triggers in Settings."]:
        d.text((x, y), p, font=font(SANS, 15), fill=(31, 35, 40))
        y += 24
    y += 16
    d.rounded_rectangle([x, y, x + 520, y + 150], 8, fill=(13, 17, 23))
    for i, line in enumerate(["$ croploop --fps 10 --quality balanced",
                              "recording 800x450 @ 10fps",
                              "spool: ~/.cache/CropLoop/take-041.spool",
                              "stop: Ctrl+Alt+Shift+S"]):
        d.text((x + 16, y + 14 + i * 26), line, font=font(MONO, 14),
               fill=(230, 237, 243))
    y += 190
    d.text((x, y), "Quality presets", font=font(SANS_B, 22),
           fill=(31, 35, 40))
    y += 40
    for p in ["Small, Balanced and Sharp trade file size against fidelity.",
              "Identical frames are coalesced, so a static screen costs",
              "almost nothing. Re-export smaller works from the spool",
              "without re-recording."]:
        d.text((x, y), p, font=font(SANS, 15), fill=(31, 35, 40))
        y += 24
    y += 14
    page.paste(_photo(520, 240, 19), (x, y))
    y += 280
    d.text((x, y), "Wayland notes", font=font(SANS_B, 22), fill=(31, 35, 40))
    y += 40
    for p in ["On Wayland, CropLoop uses the ScreenCast portal: pick a",
              "monitor or window, select the region on a still frame,",
              "then record. There is no floating frame on GNOME/KDE."]:
        d.text((x, y), p, font=font(SANS, 15), fill=(31, 35, 40))
        y += 24

    max_scroll = page_h - H
    # Scroll profile: read, scroll, read, scroll... eased segments.
    segments = [(0, 4, 0, 0), (4, 7, 0, 620), (7, 12, 620, 620),
                (12, 15, 620, 1250), (15, 20, 1250, 1250),
                (20, 23, 1250, 1900), (23, 27, 1900, 1900),
                (27, 30, 1900, max_scroll)]
    frames = []
    for k in range(n):
        t = k / fps
        off = max_scroll
        for (t0, t1, s0, s1) in segments:
            if t0 <= t <= t1:
                u = (t - t0) / (t1 - t0) if t1 > t0 else 1
                u = u * u * (3 - 2 * u)
                off = int(s0 + (s1 - s0) * u)
                break
        img = page.crop((0, off, W, off + H)).copy()
        d = ImageDraw.Draw(img)
        d.rectangle([0, 0, W, 40], fill=(255, 255, 255))
        d.line([0, 40, W, 40], fill=(208, 215, 222))
        d.text((22, 11), "CropLoop docs", font=font(SANS_B, 15),
               fill=(31, 35, 40))
        # scrollbar thumb
        th = int(H * H / page_h)
        ty = int((H - th) * off / max_scroll)
        d.rounded_rectangle([W - 10, ty + 44, W - 4, ty + 44 + th], 3,
                            fill=(175, 184, 193))
        frames.append((t, img))
    return {"name": "docs", "fps": fps, "duration_s": dur,
            "width": W, "height": H}, frames


def smooth_clip():
    """800x450@15fps 10s: shifting gradient, moving shapes, trails."""
    fps, dur = 15, 10.0
    n = int(fps * dur)
    frames = []
    prev = None
    for k in range(n):
        t = k / fps
        small = Image.new("RGB", (100, 57))
        px = small.load()
        for yy in range(57):
            for xx in range(100):
                px[xx, yy] = (
                    int(127 + 110 * math.sin(xx / 14 + t * 0.9)),
                    int(110 + 90 * math.sin(yy / 11 - t * 0.7)),
                    int(150 + 90 * math.cos((xx + yy) / 18 + t * 0.5)))
        img = small.resize((W, H), Image.BICUBIC)
        if prev is not None:  # motion trails
            img = Image.blend(prev, img, 0.72)
        d = ImageDraw.Draw(img, "RGBA")
        for i in range(5):
            cx = 400 + 300 * math.sin(t * (0.7 + i * 0.23) + i * 1.7)
            cy = 225 + 150 * math.cos(t * (0.9 + i * 0.19) + i * 2.3)
            r = 34 + 16 * math.sin(t * 2 + i)
            d.ellipse([cx - r, cy - r, cx + r, cy + r],
                      fill=(255, 255, 255, 90),
                      outline=(255, 255, 255, 200), width=3)
        d.arc([330, 155, 470, 295], start=(t * 140) % 360,
              end=(t * 140 + 240) % 360, fill=(255, 255, 255), width=8)
        d.text((24, 20), "smooth animation", font=font(SANS_B, 22),
               fill=(255, 255, 255))
        frames.append((t, img.copy()))
        prev = img
    return {"name": "smooth", "fps": fps, "duration_s": dur,
            "width": W, "height": H}, frames


CLIPS = {"terminal": terminal_clip, "docs": docs_clip, "smooth": smooth_clip}
