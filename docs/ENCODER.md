# Encoder optimisation

The dirty-rect encoder (`crates/croploop-encode`) after the first
real-hardware test: 1920×1080 at 20 fps for 7–10 s of real content
produced a 26 MB GIF. The synthetic 800×450 clips from Spike 4 /
M1 are mostly static UI, which flatters a dirty-rect encoder; real
content has grain, gradients and motion in every frame. This pass
keeps the approved design (shared palette, no dithering,
sub-rectangle diffs with transparency, coalescing) and adds lossy
knobs that mostly eat grain and gradient churn rather than detail.
No new dependencies.

## Techniques

- **Lossy colour quantisation** (`quant_step`). Source colours are
  snapped to a per-channel grid (step 4 for Balanced/Sharp, 8 for
  Small) before palette building and indexing. Near-identical
  colours merge, and — more importantly — a pixel drifting slowly
  through a gradient stops changing value every frame.
- **Change threshold against the displayed frame**
  (`change_threshold`). A pixel is redrawn only if its quantised
  colour differs from the colour currently on screen by more than
  the threshold in some channel; otherwise it stays transparent
  inside the dirty rectangle. Comparing against the displayed
  colour (not the previous source frame) bounds the error at
  threshold + palette error and prevents drift: a slow fade still
  redraws once it has moved far enough. Frames where nothing
  exceeds the threshold coalesce into the previous delay, like
  identical frames did before.
- **Palette from a full-resolution histogram.** Up to 16 evenly
  spaced frames are histogrammed at full resolution over the
  quantisation grid. The old stride sampling could step over 1–2 px
  text strokes at 1080p and miss text colours entirely.
- **Popularity/median-cut hybrid palette.** Frequent colours (flat
  backgrounds, text, UI accents — anything over 0.02% of sampled
  pixels, up to a third of the palette) are reserved verbatim; the
  remaining slots are weighted median cut. Pure population-weighted
  median cut starves rare text colours when video fills most of
  the frame, which is exactly the mixed UI+video case.
- **Adaptive palette size (Balanced).** Content with more than
  16,384 distinct quantised colours in the sample is video-like
  (the benchmark motion/mixed clips measure ~90–105k; UI/docs
  measure ~5k) and is capped at 127 palette entries. On motion
  content the smaller table and LZW code size save far more than
  the extra colours are worth; on UI content the full 255-entry
  palette is nearly free because diff frames are small.
- **Colour table and LZW minimum code size fitted to content.**
  The global table is the smallest power of two holding the
  palette plus the transparent index (which now sits right after
  the palette instead of always at 255). A flat terminal clip uses
  a 64-entry table and 6-bit minimum codes instead of 256/8-bit.
- **Frame-rate caps with delay-preserving thinning**
  (`max_fps`). Frames above the cap are dropped and their delay
  merged into the previous kept frame; total duration and the
  final frame are preserved. Error diffusion on the keep deadline
  gives the right average rate (20 fps → 15 fps cap keeps 3 of
  every 4 frames, delays 5/5/10 cs).
- **Faster LZW.** The dictionary is a flat `(prefix, byte)` table
  with generation stamps (O(1) clear) instead of a `HashMap`; it
  was the encode bottleneck on 1080p motion. The GIF is also
  assembled in memory and written only on success, so cancelling
  leaves nothing behind for any caller.
- **Lower peak memory.** Full-size frames are moved, not cloned,
  into the scaled set, and indexing/writing is a single pass that
  consumes scaled frames. Peak is roughly one BGRA copy of the
  take (~1.3 GB for 8 s of 1080p) plus the output GIF. Streaming
  two-pass over the spool remains the known fix if that ever
  matters (see M1_ENGINE.md).

Not done, deliberately: splitting the dirty rectangle into
multiple sub-rectangle images per frame. That needs 0-delay
sub-frames, which some GIF players clamp to 100 ms; transparent
runs inside one bounding box already compress well. Spatial
blur/denoise was also rejected — it would soften text, the thing
the encoder exists to keep crisp.

## Presets

| Knob | Small | Balanced (default) | Sharp |
|---|---|---|---|
| Scale | 2/3 (1080p → 1280×720) | 1.0 | 1.0 |
| Palette cap (incl. transparent) | 64 | 256, adaptive to 128 on busy content | 256 |
| Quantisation step | 8 | 4 | 4 |
| Change threshold | 16 | 8 | 3 |
| Frame-rate cap | 10 fps | 15 fps | 30 fps |

Honest trade-offs: Small gives up resolution, colours, colour
precision and frame rate — it is the sharing preset. Balanced
keeps full resolution so text stays crisp and spends its lossy
budget on grain/gradient churn and on dropping 1 in 4 frames at
20 fps. Sharp keeps the full frame rate and near-lossless colour;
on motion content it is barely smaller than the old encoder,
because that is what maximum fidelity costs. Sharp is now
measurably sharper than before (see PSNR below) — previously it
differed from Balanced only in palette sampling and could
actually produce a worse palette at 1080p.

Expected sizes from the benchmark below (8 s, 1920×1080@20):
UI scroll/text ≈ 1.7 MB Small / 4.6 MB Balanced / 6.3 MB Sharp;
static UI + moving inset ≈ 2.9 / 13 / 25 MB; full-frame motion
with grain ≈ 15 / 73 / 128 MB. The motion clip is deliberately
brutal (every pixel has ±6 grain and the whole frame moves);
real video is kinder, but full-frame 1080p motion in GIF is
inherently large and Small (or a smaller region) is the answer
there.

## Benchmark

`cargo run --release -p croploop-encode --example benchmark`
(optional `[clip] [preset]` filters). The original 800×450 clips
(terminal/docs 30 s @10 fps, smooth 10 s @15 fps) are unchanged.
New clips are 1920×1080 @20 fps, 8 s: `ui1080` (docs page scroll
with holds, header search caret, moving cursor), `motion1080`
(full-frame colour waves, moving blobs, ±6 grain, moving caption
card), `mixed1080` (static editor UI, 1024×400 moving inset,
typing line, progress bar, circling cursor). 1080p frames are
generated on demand so the benchmark never holds a whole clip
next to the encoder's frame store; generation time is therefore
inside the measured encode time for those clips (the same before
and after, so comparisons are fair, but absolute times overstate
encode-only time, especially for motion).

PSNR is measured by decoding the GIF with a small benchmark-only
reader (self-tested against the encoder's LZW) and comparing
against the source frame shown at each decoded frame's start
time, subsampling pixels. It is not reported for Small (scaled
output is not pixel-comparable). Note PSNR on scrolling/thinned
clips includes temporal lag, not just colour error.

Before numbers were measured with the benchmark extension plus a
memory-only encoder change (move instead of clone) that does not
change output bytes — verified against the M1 table (terminal
28.2 KiB, docs 1,321.5 KiB, smooth 6,514.3 KiB, Balanced).

Sizes in KiB; PSNR in dB (Balanced/Sharp only).

| Clip | Preset | Before | After | Change | PSNR before → after |
|---|---|---:|---:|---:|---|
| terminal | Small | 24.3 | 20.1 | −17% | — |
| terminal | Balanced | 28.2 | 27.6 | −2% | 44.8 → 48.2 |
| terminal | Sharp | 25.5 | 27.6 | +8% | 42.8 → 48.2 |
| docs | Small | 944.3 | 710.2 | −25% | — |
| docs | Balanced | 1,321.5 | 1,368.5 | +4% | 42.7 → 42.1 |
| docs | Sharp | 1,314.9 | 1,426.8 | +9% | 41.3 → 42.3 |
| smooth | Small | 3,630.2 | 1,432.2 | −61% | — |
| smooth | Balanced | 6,514.3 | 4,429.5 | −32% | 29.1 → 26.1 |
| smooth | Sharp | 6,525.8 | 6,353.3 | −3% | 29.1 → 28.2 |
| ui1080 | Small | 4,069.5 | 1,725.5 | −58% | — |
| ui1080 | Balanced | 5,700.9 | 4,715.5 | −17% | 40.9 → 40.7 |
| ui1080 | Sharp | 5,807.7 | 6,434.1 | +11% | 37.7 → 41.9 |
| motion1080 | Small | 54,453.7 | 15,060.8 | −72% | — |
| motion1080 | Balanced | 135,351.8 | 75,061.9 | −45% | 29.3 → 27.5 |
| motion1080 | Sharp | 135,774.2 | 131,481.3 | −3% | 29.3 → 29.5 |
| mixed1080 | Small | 10,041.6 | 2,940.6 | −71% | — |
| mixed1080 | Balanced | 25,207.5 | 13,380.4 | −47% | 36.1 → 33.9 |
| mixed1080 | Sharp | 24,881.0 | 25,392.6 | +2% | 36.4 → 36.2 |

Reading the results:

- The target was a 40–60% reduction on motion content at
  Balanced: motion1080 −45% and mixed1080 −47% meet it, with
  PSNR down 1.8–2.2 dB (the lossy budget being spent). Small is
  −71–72% on those clips.
- Text/UI quality holds: ui1080 Balanced PSNR 40.7 dB vs 40.9
  before at −17% size; terminal PSNR improves. Docs Balanced is
  the one size regression (+4%, PSNR −0.6 dB) — the adaptive
  palette gives docs-like content the full 255 colours because
  diff frames are small; the old 255-colour palette with stride
  sampling happened to be slightly smaller there.
- Sharp trades size for fidelity on UI clips (+8–11%) with
  PSNR up 1–4.2 dB; on motion it is roughly size-neutral.
- Encode times (same machine, generation included at 1080p)
  improved where it matters: ui1080 Balanced 11.5 s → 5.4 s,
  mixed1080 Balanced 11.4 s → 7.8 s, motion1080 Balanced
  30.0 s → 19.5 s, despite the full-resolution histogram.
  The small 800×450 clips are slightly slower than before
  (terminal Balanced 0.28 s → 0.57 s) because of histogramming;
  still far inside the stop-tail budget.

## Limitations

- Synthetic clips only. Real-content size/quality (the 26 MB
  take) needs re-measuring on hardware; the motion clip's grain
  is harsher than typical screen content and kinder than a noisy
  camera feed.
- PSNR is a proxy. Text readability at 100% zoom, scroll
  smoothness at the 15 fps Balanced cap, and threshold ghosting
  on slow fades need eyeballs on real clips.
- Peak memory is still roughly one BGRA copy of the take.
- The 16,384 distinct-colour adaptive-palette threshold is tuned
  on these clips; real UI with a photographic wallpaper may cross
  it and get the 127-entry palette (still decent, just not
  maximal).
