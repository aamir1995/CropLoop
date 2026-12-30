"""Candidate encoders for Spike 4.

1. dirty_rect: shared palette, no dithering, identical-frame coalescing,
   sub-rectangle diff frames with transparency (hand-rolled GIF89a).
2. pillow_naive: Pillow save_all baseline.
3. gifski_cli: external gifski binary if available.
"""
import os
import subprocess
import tempfile
import time

import numpy as np
from PIL import Image

from gifwrite import write_gif
from timing import quantize_delays

TRANSPARENT = 255
PALETTE_COLORS = 255  # + 1 reserved transparent index


def shared_palette(frames, sample_step=5):
    """Build one 255-color palette from sampled frames (median cut)."""
    samples = [img for (_t, img) in frames[::sample_step]]
    strip = Image.new("RGB", (samples[0].width, samples[0].height * len(samples)))
    for i, img in enumerate(samples):
        strip.paste(img, (0, i * img.height))
    strip.thumbnail((800, 800 * len(samples) // 4))
    q = strip.quantize(colors=PALETTE_COLORS, method=Image.MEDIANCUT)
    pal = q.getpalette()[:PALETTE_COLORS * 3]
    palette = [tuple(pal[i * 3:i * 3 + 3]) for i in range(PALETTE_COLORS)]
    palette.append((0, 0, 0))  # transparent slot
    pal_img = Image.new("P", (1, 1))
    flat = [c for rgb in palette for c in rgb]
    pal_img.putpalette(flat)
    return palette, pal_img


def quantize_frames(frames, pal_img):
    out = []
    for (_t, img) in frames:
        q = img.quantize(palette=pal_img, dither=Image.NONE)
        out.append(np.asarray(q, dtype=np.uint8))
    return out


def encode_dirty_rect(frames, stop_pts, path):
    """frames: [(pts, RGB image)]. Returns stats dict."""
    t0 = time.perf_counter()
    palette, pal_img = shared_palette(frames)
    indexed = quantize_frames(frames, pal_img)
    delays = quantize_delays([t for (t, _i) in frames], stop_pts)
    h, w = indexed[0].shape
    gif_frames = []
    prev = None
    coalesced = 0
    for idx, delay in zip(indexed, delays):
        if prev is not None and np.array_equal(idx, prev):
            gif_frames[-1]["delay_cs"] += delay
            coalesced += 1
            continue
        if prev is None:
            gif_frames.append({"indices": idx, "x": 0, "y": 0,
                               "delay_cs": delay, "transparent_index": None})
        else:
            diff = idx != prev
            ys, xs = np.nonzero(diff)
            x0, x1, y0, y1 = xs.min(), xs.max() + 1, ys.min(), ys.max() + 1
            crop = idx[y0:y1, x0:x1].copy()
            crop[~diff[y0:y1, x0:x1]] = TRANSPARENT
            gif_frames.append({"indices": crop, "x": int(x0), "y": int(y0),
                               "delay_cs": delay,
                               "transparent_index": TRANSPARENT})
        prev = idx
    size = write_gif(path, w, h, palette, gif_frames)
    return {"bytes": size, "encode_s": time.perf_counter() - t0,
            "frames_in": len(frames), "frames_out": len(gif_frames),
            "coalesced": coalesced}


def encode_pillow_naive(frames, stop_pts, path):
    t0 = time.perf_counter()
    delays = quantize_delays([t for (t, _i) in frames], stop_pts)
    imgs = [img for (_t, img) in frames]
    imgs[0].save(path, save_all=True, append_images=imgs[1:],
                 duration=[d * 10 for d in delays], loop=0, optimize=True)
    return {"bytes": os.path.getsize(path),
            "encode_s": time.perf_counter() - t0,
            "frames_in": len(frames), "frames_out": len(frames),
            "coalesced": 0}


def gifski_path():
    for cand in (os.path.expanduser("~/.cargo/bin/gifski"), "gifski"):
        try:
            r = subprocess.run([cand, "--version"], capture_output=True,
                               text=True, timeout=10)
            if r.returncode == 0:
                return cand, r.stdout.strip()
        except (OSError, subprocess.TimeoutExpired):
            pass
    return None, None


def encode_gifski(frames, fps, path, quality=90, fast=False,
                  motion_quality=None, lossy_quality=None):
    exe, _ver = gifski_path()
    if exe is None:
        return None
    t0 = time.perf_counter()
    with tempfile.TemporaryDirectory() as td:
        pngs = []
        for i, (_t, img) in enumerate(frames):
            p = os.path.join(td, f"{i:05d}.png")
            img.save(p)
            pngs.append(p)
        cmd = [exe, "--fps", str(fps), "--quality", str(quality),
               "-o", path] + (["--fast"] if fast else [])
        if motion_quality is not None:
            cmd += ["--motion-quality", str(motion_quality)]
        if lossy_quality is not None:
            cmd += ["--lossy-quality", str(lossy_quality)]
        cmd += pngs
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
        if r.returncode != 0:
            raise RuntimeError(f"gifski failed: {r.stderr[-500:]}")
    return {"bytes": os.path.getsize(path),
            "encode_s": time.perf_counter() - t0,
            "frames_in": len(frames), "frames_out": None, "coalesced": None}
