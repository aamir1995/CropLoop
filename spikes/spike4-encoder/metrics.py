"""SSIM (uniform-window, grayscale) + PSNR, decoded-GIF vs source."""
import numpy as np
from PIL import Image


def _box_blur(a, k=11):
    pad = k // 2
    a = np.pad(a, pad, mode="edge")
    c = np.cumsum(np.cumsum(a, axis=0), axis=1)
    c = np.pad(c, ((1, 0), (1, 0)), mode="constant")
    out = (c[k:, k:] - c[:-k, k:] - c[k:, :-k] + c[:-k, :-k]) / (k * k)
    return out


def ssim_gray(a, b):
    a = a.astype(np.float64)
    b = b.astype(np.float64)
    mu_a, mu_b = _box_blur(a), _box_blur(b)
    var_a = _box_blur(a * a) - mu_a ** 2
    var_b = _box_blur(b * b) - mu_b ** 2
    cov = _box_blur(a * b) - mu_a * mu_b
    c1, c2 = (0.01 * 255) ** 2, (0.03 * 255) ** 2
    s = ((2 * mu_a * mu_b + c1) * (2 * cov + c2) /
         ((mu_a ** 2 + mu_b ** 2 + c1) * (var_a + var_b + c2)))
    return float(s.mean())


def psnr(a, b):
    mse = float(np.mean((a.astype(np.float64) - b.astype(np.float64)) ** 2))
    if mse == 0:
        return float("inf")
    return 10 * np.log10(255 ** 2 / mse)


def decode_gif_frames(path):
    """Returns [(start_pts_s, RGB image)] using frame durations."""
    img = Image.open(path)
    frames = []
    t = 0.0
    try:
        while True:
            frames.append((t, img.convert("RGB").copy()))
            t += img.info.get("duration", 100) / 1000
            img.seek(img.tell() + 1)
    except EOFError:
        pass
    return frames


def quality_vs_source(gif_path, source_frames, sample_step=10):
    """Compare decoded frames to source at matching indices.

    Encoders may coalesce/drop frames; index matching is approximate for
    gifski. We align by proportional position and sample.
    """
    decoded = decode_gif_frames(gif_path)
    ssims, psnrs = [], []
    n_src, n_dec = len(source_frames), len(decoded)
    starts = [t for (t, _i) in decoded]
    import bisect
    for i in range(0, n_src, sample_step):
        j = max(0, bisect.bisect_right(starts, source_frames[i][0]) - 1)
        src = np.asarray(source_frames[i][1].convert("L"))
        dec = np.asarray(decoded[j][1].convert("L"))
        ssims.append(ssim_gray(src, dec))
        psnrs.append(psnr(src, dec))
    # Text sharpness proxy: gradient energy ratio on a mid frame.
    mid = n_src // 2
    import bisect
    j = max(0, bisect.bisect_right(starts, source_frames[mid][0]) - 1)
    src = np.asarray(source_frames[mid][1].convert("L"), dtype=np.float64)
    dec = np.asarray(decoded[j][1].convert("L"), dtype=np.float64)
    ge = lambda a: float(np.mean(np.abs(np.diff(a, axis=1))) +
                         np.mean(np.abs(np.diff(a, axis=0))))
    return {"ssim_mean": round(float(np.mean(ssims)), 4),
            "ssim_min": round(float(np.min(ssims)), 4),
            "psnr_mean_db": round(float(np.mean(
                [p for p in psnrs if p != float("inf")])), 2),
            "decoded_frames": n_dec,
            "gradient_energy_ratio": round(ge(dec) / ge(src), 3)}
