# M1 engine: timing, spool, encoder

Rust port of the Spike 4 Python prototype
(`spikes/spike4-encoder/`), per `WINDOWS_BETA_PLAN.md` M1.
Engine crates have no Tauri dependency. Approved: the
dirty-rect encoder as the sole automatic encoder on 2026-12-30;
gifski is not shipped. A later optimisation pass (lossy
quantisation, change threshold, adaptive palette, preset
frame-rate caps) is documented in docs/ENCODER.md; preset
definitions and benchmark numbers there supersede the ones
below.

## What landed

- **`croploop-core::timing`** — actual-timestamp centisecond
  quantization (`q = round(pts × 100)`, strictly increasing,
  minimum delay 2 cs, stop clock sets the final duration) and the
  hold-newest frame-rate limiter (immediate emit at start/resume,
  flush on stop). All 11 Spike 4 timing checks ported (the fps
  loop counts as five), with a deterministic xorshift RNG standing
  in for Python's seeded `random` — same distributions and
  assertions, different exact draws.
- **`croploop-encode::DirtyRectEncoder`** — shared median-cut
  palette (independent implementation; the prototype used
  Pillow's quantizer), zero dithering, identical-frame coalescing,
  sub-rectangle diff frames with transparency, hand-rolled
  GIF89a/LZW writer, behind the existing `Encoder` trait.
  Quality presets: Small = 0.75 scale + 128 colours, Balanced =
  full size + 256 colours, Sharp = full size + 256 colours with
  palette sampled from every frame (Balanced/Small sample up to 60
  evenly spaced frames; the prototype's every-5th-frame sampling
  could miss late-appearing colours in short clips). One palette
  index is reserved for transparency. Progress callback per frame
  indexed; cancellation returns `EncodeError::Cancelled` and the
  spool is retained by the caller.
- **`croploop-spool`** — writer/reader over the M0 header layout.
  Changed-rectangle chunks (keyframe first, every 100 frames, or
  when >60% of the canvas changed; identical frames are
  timestamp-only chunks), QOI + zlib payloads, overlay metadata
  (cursor/click) stored per frame and composited at encode time,
  length+CRC-32 chunk framing, End chunk carrying the stop clock.
  Recovery reads every complete chunk before the first
  torn/corrupt one; ending without an End chunk is reported as
  truncated (crash/quit), even if the cut lands on a chunk
  boundary. 500 MB default cap: `WrittenWarnCap` past 80%,
  `CapReached` refuses further frames so the caller stops and
  saves; `finish` still appends the End chunk. Cache-folder
  helper per OS (Linux `$XDG_CACHE_HOME/CropLoop`, macOS
  `~/Library/Caches/CropLoop`, Windows
  `%LOCALAPPDATA%\CropLoop\Cache`), spool files created `0600`
  and the cache dir `0700` on Unix. Crash-truncation recovery
  tests at 25/50/90% ported from `benchmark.py`, plus a
  corrupt-chunk CRC test.

## Compression choice: flate2 (zlib), not zstd

The prototype measured QOI+zlib at 92 KiB for the terminal spool
(vs 181 KiB bare QOI, 57 KiB WebP-lossless). `flate2` with the
pure-Rust `miniz_oxide` backend reproduces that format exactly
(zlib level 6), adds no C dependency or build toolchain risk on
any of the three OSes, and keeps the installer-size budget safe.
zstd would likely shave spool size further but binds the C zstd
library; spool size is already two orders of magnitude under the
50 MB budget, so the simpler dependency wins. Revisit only if
real-content spools approach the cap.

## Dependencies added

| Crate | Version | Licence | Used by |
|---|---|---|---|
| flate2 | 1.2.0 | MIT OR Apache-2.0 | croploop-spool (zlib) |
| miniz_oxide | 0.9.1 | MIT OR Apache-2.0 | flate2 backend |
| adler2 | 2.0.1 | MIT OR Apache-2.0 OR Zlib | miniz_oxide |
| simd-adler32 | 0.3.10 | MIT | miniz_oxide |
| crc32fast | 1.5.6 | MIT OR Apache-2.0 | flate2 |
| cfg-if | 1.0.5 | MIT OR Apache-2.0 | crc32fast |

All AGPL-compatible. QOI, CRC-32, median-cut and GIF LZW are
hand-rolled in-tree (no dependency), as in the prototype.
`croploop-encode` dev-depends on `croploop-spool` for the
benchmark example only.

## Benchmark vs Spike 4 prototype

`cargo run --release -p croploop-encode --example benchmark`
(also wired into CI). Clips are **equivalent, not
pixel-identical**: same dimensions, frame counts, durations,
layout, colours and motion profiles as `clips.py`, but text is
deterministic glyph blocks instead of DejaVu rasterization (no
font engine in the engine crates). Local run on the Muse VM
(4 cores), 2026-12-30:

| Clip | Prototype GIF | Rust GIF | Prototype encode | Rust encode |
|---|---|---|---|---|
| terminal 800×450@10, 30 s | 28.0 KiB | 28.2 KiB | 2.88 s | 1.29 s |
| docs 800×450@10, 30 s | 1,369.6 KiB | 1,321.5 KiB | 5.25 s | 0.87 s |
| smooth 800×450@15, 10 s | 6,300.9 KiB | 6,514.3 KiB | 15.7 s | 2.19 s |
| terminal spool (QOI+zlib) | 92 KiB | 79.5 KiB | — | write 0.21 s, read 0.03 s |

Frames coalesced 184/300 on terminal and docs (prototype:
181/184 — clip content differs slightly). Re-export from spool
reproduces the terminal GIF byte-for-byte. Crash truncation at
25/50/90% recovered 65/100/200 frames with truncation detected
(prototype: 55/100/200 on its spool).

Reading the differences: terminal/docs match or beat the
prototype; smooth is ~3% larger, within clip-generation
differences (analytic gradient vs bicubic-upscaled small image)
and palette-implementation differences. Encode times are 2–7×
faster than the Python prototype and far inside the stop-tail
budget (≤10 s for 30 s at 800×450@10). Further encoder
optimization (LZW table, indexing) is possible but not needed
for the budget.

## What's unproven

- **Real content.** Synthetic clips only, as in Spike 4. Subpixel
  text, photo/video noise and the size comparison against established tools on real
  UI clips remain open (real-hardware checklist).
- **SSIM/readability** not re-measured for the Rust palette;
  sizes suggest parity, but the zoomed-text check needs real
  clips.
- **Memory.** The encoder collects frames before writing (shared
  palette), so peak RAM is roughly the BGRA frames plus indexed
  frames — fine at beta sizes, unmeasured against budgets.
  Streaming two-pass over the spool is the known fix if needed.
- **fmt/clippy** were not installed on the build VM; CI is the
  first check. Code was written warning-free under `cargo test`.
- Spool format is v1 and internal; the future editor may revise
  it. Bare-QOI chunks (codec 2) are read-only compatibility with
  prototype spools.
