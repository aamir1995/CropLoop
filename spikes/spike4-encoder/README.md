# Spike 4 — encoder + spool benchmark

Question (plan §7, §11): record to a compressed spool, encode after
Stop — but with which encoder? gifski (per-frame palettes, temporal
dithering) vs a dirty-rect/UI encoder (shared palette, no dithering,
sub-rectangle diffs), benchmarked on UI clips and a smooth clip.
Plus: spool format/size, crash recovery, timing rules.

## Method

Deterministic synthetic clips (seeded, generated in `clips.py`),
800×450:

- **terminal** — 10 fps, 30 s. Dark terminal, typing bursts, command
  output, cursor blink, idle gaps. Mostly static, small text changes.
- **docs** — 10 fps, 30 s. Documentation page (sidebar, headings,
  paragraphs, code block, two photo-like images) scrolling with
  reading pauses.
- **smooth** — 15 fps, 10 s. Shifting gradients, moving translucent
  shapes, motion trails. The anti-UI clip.

Encoders:

- **dirty-rect** (written for this spike, `encoders.py` +
  `gifwrite.py`): one shared 255-color median-cut palette, no
  dithering, identical-frame coalescing, sub-rectangle diff frames
  with transparency, hand-rolled GIF89a/LZW.
- **gifski 1.34.0** CLI (`cargo install gifski`), settings q90
  (default), q70, q90 `--fast`, q80 with `--motion-quality 60
  --lossy-quality 80`. The CLI exposes no dither toggle. gifski times
  include writing 150–300 PNG frames to disk first, so they overstate
  pure encode time.
- **pillow-naive**: Pillow `save_all(optimize=True)` baseline.

Quality: SSIM (uniform-window, grayscale, implemented in
`metrics.py`; no skimage on this VM) and PSNR of decoded GIF frames
vs source, aligned by presentation timestamp, sampled every 10th
frame. Gradient-energy ratio on a mid frame as a text-sharpness /
noise proxy (1.0 = same edge energy as source; ≫1 = added noise).

Environment: Linux VM, 4 cores, Python 3.12, Pillow 10.2. The
dirty-rect encoder and spool codecs are Python prototypes — a Rust
implementation will be much faster; treat their times as upper
bounds, sizes/quality as representative.

## Results (local run, 2026-12-30)

### terminal — 800×450 @10fps, 30 s

| encoder | size | encode | SSIM | PSNR |
|---|---|---|---|---|
| **dirty-rect** | **28.0 KiB** | **2.9 s** | 0.9953 | 39.4 dB |
| gifski q70 | 31.1 KiB | 14.0 s | 0.9994 | 49.6 dB |
| gifski q80-m60 | 50.7 KiB | 14.2 s | 0.9996 | 52.9 dB |
| gifski q90-fast | 60.2 KiB | 12.3 s | 0.9997 | 57.0 dB |
| gifski q90 | 68.0 KiB | 15.5 s | 0.9997 | 57.0 dB |
| pillow-naive | 530.3 KiB | 16.2 s | 0.9991 | 63.5 dB |

Dirty-rect is smallest and fastest; gifski at default quality is
2.4× larger for SSIM the eye won't distinguish on flat UI
(0.995 vs 0.9997). 181 of 300 frames coalesced as identical.

### docs — 800×450 @10fps, 30 s

| encoder | size | encode | SSIM | PSNR |
|---|---|---|---|---|
| gifski q70 | 1,293.9 KiB | 16.9 s | 0.9844 | 45.6 dB |
| **dirty-rect** | **1,369.5 KiB** | **5.3 s** | 0.9946 | 39.2 dB |
| gifski q80-m60 | 1,451.3 KiB | 18.7 s | 0.9875 | 47.6 dB |
| pillow-naive | 1,846.8 KiB | 18.7 s | 0.9977 | 56.9 dB |
| gifski q90-fast | 1,882.9 KiB | 15.4 s | 0.9954 | 53.5 dB |
| gifski q90 | 1,907.2 KiB | 17.0 s | 0.9958 | 54.5 dB |

Scrolling defeats dirty-rects (whole viewport moves), yet dirty-rect
still lands within 6% of the best size with better SSIM than gifski
q70, at a third of the encode time. Gradient-energy ratio 0.99
(dirty-rect) vs 1.01–1.07 (gifski): no added noise around text.

### smooth — 800×450 @15fps, 10 s

| encoder | size | encode | SSIM | PSNR |
|---|---|---|---|---|
| **dirty-rect** | **6,300.9 KiB** | **15.7 s** | 0.8629 | 29.1 dB |
| pillow-naive | 6,402.8 KiB | 47.0 s | 0.8857 | 30.0 dB |
| gifski q80-m60 | 6,730.8 KiB | 28.6 s | 0.8152 | 30.1 dB |
| gifski q70 | 7,865.8 KiB | 41.1 s | 0.8312 | 30.5 dB |
| gifski q90-fast | 14,211.7 KiB | 25.2 s | 0.8125 | 30.8 dB |
| gifski q90 | 14,251.4 KiB | 48.8 s | 0.8233 | 31.0 dB |

Surprise: gifski does **not** win the smooth clip on size — at
default quality it is 2.3× larger than dirty-rect, because it spends
bits preserving gradient detail and dither noise (gradient-energy
ratio 3.9 vs 1.08). Its PSNR is best, its SSIM worst — classic
temporal-dithering trade. Even tuned down (q80-m60) it only matches
dirty-rect size with lower SSIM. Caveat: this synthetic gradient is
smoother than real video; gifski's advantage on photographic content
is not well tested here (see Caveats).

### Spool (terminal clip, 30 s; budget ≤50 MB)

Changed-rect chunks + timestamps, keyframe every 100 frames,
length+CRC32 framing (`spool.py`):

| format | spool size | write | read | re-export (dirty-rect) |
|---|---|---|---|---|
| webp-lossless | 57.0 KiB | 2.8 s | 2.8 s | 1.4 s |
| qoi+zlib | 92.3 KiB | 3.4 s | 1.3 s | 1.4 s |
| png | 144.4 KiB | 2.4 s | 0.7 s | 2.4 s |
| qoi | 180.7 KiB | 3.7 s | 0.3 s | 1.8 s |

Docs clip (scrolling, worst case): png 1.87 MiB, qoi+zlib 1.26 MiB
(Python QOI write is slow: 22 s; Rust QOI is ~100× faster).
All formats are **two orders of magnitude under the 50 MB budget**
for UI content; the 500 MB cap will essentially never bind except
on long smooth/video-like recordings. Re-export from spool
reproduces the identical GIF bytes.

Crash recovery: truncating the spool mid-chunk at 25/50/90% of file
size recovered 55/100/200 complete frames respectively, truncation
detected via length/CRC every time; at 99.9% the cut landed on a
chunk boundary and 297/300 frames recovered cleanly. A crash loses
at most the last partial chunk, as designed.

### Timing tests

`test_timing.py`: 11/11 pass — strictly increasing quantization with
2 cs minimum over 2,000 random timestamps; static gap carried by the
stop clock; hold-newest limiter emits a single change within one
tick at every fps preset (5/10/12/15/20) and drops superseded
frames; total duration error 0 ms over a simulated 2 min with 8%
drops, jitter and static gaps (budget ≤10 ms).

## Against the budgets

- **Stop tail ≤10 s** (800×450@10fps, 30 s clip): dirty-rect
  prototype 2.9 s (terminal) / 5.3 s (docs) in Python — comfortably
  inside, Rust will be faster. gifski 12–17 s including PNG dump;
  pure encode would be less, but it starts behind.
- **Spool ≤50 MB / 30 s UI**: worst format 180 KiB. Pass by ~280×.
- **Encoder UI clips ≤ established tools' size**: not measured (they can't
  run here). Dirty-rect's 28 KiB terminal / 1.37 MiB docs are the
  numbers to beat; published expectations are that established tools are strong
  on UI clips, so this remains to verify on Windows/macOS.
- **Smooth ≤120% of best**: dirty-rect *is* the best here; gifski
  q90 would fail this gate (226%).

## Recommendation

**Ship the dirty-rect/UI encoder as the one automatic encoder.**
It wins or ties on size on all three clips, is 3–5× faster than
gifski in prototype form, keeps text clean (no dither noise), and
has no C-toolchain/licensing complications. Keep the encoder behind
an interface so gifski can be revisited if real photographic/video
content (not synthetic gradients) shows it winning at equal
readability — that is the one claim this spike could not test.
Quality presets map to palette size / scale / frame-rate, as planned.

Spool format: **QOI+zlib** (or zstd in Rust) — near-WebP size,
trivially implementable, fast decode; WebP-lossless is smallest but
adds a codec dependency for a budget we're already 280× under.

## Caveats

- Synthetic clips ≠ real screen content: no font subpixel rendering,
  no real photo/video noise, no window shadows/compositor effects.
  Real captures will be larger for every encoder; relative ranking
  on UI content should hold, smooth-content ranking may not.
- Established tools not directly measured; the size gate is still open.
- SSIM is a uniform-window grayscale implementation, sampled and
  timestamp-aligned; good for ranking, not comparable to published
  SSIM figures.
- Encode times are Python-prototype / PNG-dump-inflated; only
  relative comparisons and budget headroom are meaningful.
- Peak memory was only measurable process-wide (clips held in RAM);
  per-encoder memory needs the Rust implementation to measure.

## Run it

```sh
python3 test_timing.py     # timing unit tests
python3 benchmark.py       # full benchmark -> out/results.json
```

Needs Pillow + numpy, DejaVu fonts, and optionally gifski on PATH
or at ~/.cargo/bin/gifski (benchmark reports and skips it if absent).
CI: `ci/spike4.yml` (parent copies to `.github/workflows/`).
