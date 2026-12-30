"""Spike 4 benchmark: encoders x clips, spool formats, crash recovery.

Writes out/results.json and prints a table. Run: python3 benchmark.py
"""
import json
import os
import resource
import time

import clips as clipmod
import encoders
import metrics
import spool as spoolmod

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "out")


def peak_rss_mb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024


def main():
    os.makedirs(OUT, exist_ok=True)
    results = {"environment": {}, "clips": {}, "spool": {}, "crash_recovery": {}}
    exe, ver = encoders.gifski_path()
    results["environment"] = {"gifski": ver or "NOT AVAILABLE",
                              "cpu_count": os.cpu_count()}
    print(f"gifski: {ver or 'NOT AVAILABLE'}")

    generated = {}
    for name, gen in clipmod.CLIPS.items():
        t0 = time.perf_counter()
        meta, frames = gen()
        generated[name] = (meta, frames)
        print(f"clip {name}: {len(frames)} frames generated "
              f"in {time.perf_counter()-t0:.1f}s")

    for name, (meta, frames) in generated.items():
        stop = meta["duration_s"]
        entry = {"meta": meta, "encoders": {}}
        jobs = [
            ("dirty-rect", lambda p: encoders.encode_dirty_rect(frames, stop, p)),
            ("pillow-naive", lambda p: encoders.encode_pillow_naive(frames, stop, p)),
            ("gifski-q90", lambda p: encoders.encode_gifski(frames, meta["fps"], p, 90)),
            ("gifski-q70", lambda p: encoders.encode_gifski(frames, meta["fps"], p, 70)),
            ("gifski-q90-fast", lambda p: encoders.encode_gifski(frames, meta["fps"], p, 90, fast=True)),
            ("gifski-q80-m60", lambda p: encoders.encode_gifski(frames, meta["fps"], p, 80, motion_quality=60, lossy_quality=80)),
        ]
        for enc_name, fn in jobs:
            path = os.path.join(OUT, f"{name}-{enc_name}.gif")
            try:
                stats = fn(path)
            except Exception as exc:
                entry["encoders"][enc_name] = {"error": f"{type(exc).__name__}: {exc}"}
                print(f"{name:9s} {enc_name:16s} ERROR {exc}")
                continue
            if stats is None:
                entry["encoders"][enc_name] = {"error": "gifski not available"}
                continue
            stats.update(metrics.quality_vs_source(path, frames))
            stats["peak_rss_mb_process"] = round(peak_rss_mb(), 1)
            entry["encoders"][enc_name] = stats
            print(f"{name:9s} {enc_name:16s} {stats['bytes']/1024:9.1f} KiB  "
                  f"{stats['encode_s']:6.2f}s  SSIM {stats['ssim_mean']:.4f}  "
                  f"PSNR {stats['psnr_mean_db']:.1f}dB  "
                  f"frames {stats['frames_in']}->{stats['decoded_frames']}")
        results["clips"][name] = entry

    # --- spool formats on terminal clip (budget: 800x450 UI 30s <= 50MB)
    _meta, frames = generated["terminal"]
    for codec in ("png", "webp-lossless", "qoi", "qoi+zlib"):
        path = os.path.join(OUT, f"terminal.spool-{codec}")
        stats = spoolmod.write_spool(frames, codec, path)
        t0 = time.perf_counter()
        back, n, trunc = spoolmod.read_spool(path)
        read_s = time.perf_counter() - t0
        # re-export from spool with dirty-rect encoder
        re_path = os.path.join(OUT, f"terminal-reexport-{codec}.gif")
        re_stats = encoders.encode_dirty_rect(back, 30.0, re_path)
        stats.update({"read_s": round(read_s, 3), "frames_back": n,
                      "truncated": trunc,
                      "reexport_s": round(re_stats["encode_s"], 2),
                      "reexport_bytes": re_stats["bytes"]})
        results["spool"][codec] = stats
        print(f"spool {codec:14s} {stats['bytes']/1024:9.1f} KiB  "
              f"write {stats['write_s']:.2f}s read {read_s:.2f}s "
              f"re-export {re_stats['encode_s']:.2f}s")

    # spool on docs clip too (scroll = worst case dirty rects)
    _meta, frames = generated["docs"]
    for codec in ("png", "qoi+zlib"):
        path = os.path.join(OUT, f"docs.spool-{codec}")
        stats = spoolmod.write_spool(frames, codec, path)
        results["spool"][f"docs-{codec}"] = stats
        print(f"spool docs-{codec:9s} {stats['bytes']/1024/1024:9.2f} MiB  "
              f"write {stats['write_s']:.2f}s")

    # --- crash recovery: truncate spool mid-chunk at several points
    src = os.path.join(OUT, "terminal.spool-qoi+zlib")
    data = open(src, "rb").read()
    for frac in (0.25, 0.5, 0.9, 0.999):
        cut = os.path.join(OUT, "truncated.spool")
        with open(cut, "wb") as fh:
            fh.write(data[:int(len(data) * frac)])
        back, n, trunc = spoolmod.read_spool(cut)
        results["crash_recovery"][str(frac)] = {
            "recovered_frames": n, "truncated_detected": trunc,
            "last_pts_s": back[-1][0] if back else None}
        print(f"crash trunc {frac}: recovered {n} frames, "
              f"last pts {back[-1][0] if back else None}s, detected={trunc}")

    with open(os.path.join(OUT, "results.json"), "w") as fh:
        json.dump(results, fh, indent=2)
    print(f"\nwrote {OUT}/results.json")


if __name__ == "__main__":
    main()
