# Encoder optimisation

The dirty-rect encoder (`crates/croploop-encode`) after two
optimisation passes. The first followed the initial real-hardware
test (1920×1080 at 20 fps for 7–10 s of real content produced a
26 MB GIF): lossy colour quantisation, a change threshold against
the displayed frame, an adaptive palette, fitted colour-table/LZW
sizes and preset frame-rate caps cut synthetic motion files by
45% at Balanced. Files were still reported big at 1080p/20 fps
unless quality or resolution was heavily degraded, so the second
pass (below) makes the lossy knobs content-adaptive and retunes
the presets. No new dependencies in either pass.

The design throughout: shared palette, no dithering,
sub-rectangle diffs with transparency, identical-frame
coalescing, record-to-spool then encode after Stop.

## Second pass: content-adaptive ("busy") settings

The benchmark clips separate cleanly by distinct quantised
colours in the sampled histogram: UI/docs/terminal measure
57–5,857, motion/mixed/smooth measure ~90–105k. Content over
16,384 distinct colours is treated as video-like ("busy") and
switches to a second set of knobs; UI-like content keeps the
crisp base settings, so text recording is unchanged (ui1080
Balanced is within 0.4% of its previous size at the same PSNR).

- **Perceptual change threshold for busy content.** The redraw
  test compares the quantised colour against the displayed
  colour (error bounded, no drift, as before), but with a
  luma-weighted RMS metric (weights 3/4/2 for R/G/B, the same
  weights as nearest-colour mapping) instead of the largest
  single-channel difference. Blue-only drift is tolerated,
  green/luma changes redraw. Measured alone at threshold 12 on
  motion1080: −8% size at −0.1 dB, where the max-channel metric
  at 12 gave −2%. At the shipped busy threshold of 18, combined
  with the palette and frame-rate changes below, motion1080
  Balanced is −51% at −2.0 dB. The perceptual metric is *not*
  used for Balanced UI content: there it measured 3–6% larger
  files than the max-channel metric at thresholds 4–8 (exact UI
  colours; suppressing a pixel breaks LZW strings without saving
  a redraw), so Balanced base keeps max-channel 8. Small and
  Sharp use the perceptual metric throughout (16 and 5), where it
  measured neutral-to-better.
- **Smaller busy palette: 63 entries** (was 127), so busy
  content uses a 64-entry colour table and 6-bit LZW minimum
  codes. Alone, 127→63 entries measured −26% on motion1080 and
  −28% on mixed1080 at about −2 dB; the refinement below claws
  some of that back. Frequent colours are still reserved
  verbatim, so text colours in a mostly-video frame stay exact.
- **Variance median cut + Lloyd refinement**, applied when the
  palette is small relative to the colour population (busy
  content or a ≤64-entry palette). Median-cut boxes split by
  weighted SSE instead of population × range, then three Lloyd
  (k-means) iterations move non-reserved entries to their
  assigned colours' weighted centroids; reserved colours never
  move. At a 63-entry palette this measured a further −7% size
  and +0.4 dB on motion1080, −2% and +0.4 dB on mixed1080. It is
  deliberately not applied to UI-like content at a 255-entry
  palette, where a more exact palette only adds index churn
  (measured +3–6% size for +0.5–1.0 dB on ui1080/docs).
- **Lower busy frame-rate cap**: Balanced 15→12 fps, Small
  10→8 fps for busy content only; UI scroll keeps 15 fps at
  Balanced. Delay-preserving thinning as before. 15→12 fps alone
  measured −18% on motion1080 at unchanged PSNR (the cost is
  smoothness, which PSNR does not capture).
- **Small is now genuinely small**: scale 1/2 (1080p → 960×540,
  was 2/3 → 1280×720), quantisation step 4 (was 8; the coarser
  grid measured *larger* on motion content because the palette
  fits better and indices churn more), perceptual threshold
  16/20, 10/8 fps. Small motion1080 is −62% (15.1 MB → 5.7 MB
  for 8 s); Small ui1080 is −36% at 960×540.
- **Sharp** keeps full resolution, 255 colours and 30 fps; the
  perceptual threshold (5, replacing max-channel 3) plus palette
  refinement on busy content make it slightly smaller *and*
  slightly higher-PSNR on motion/mixed (−3%/−6%, +0.3/+0.4 dB).

The histogram is now taken before frame-rate thinning, so the
busy decision can choose the thinning rate; sampling frames that
will be thinned only widens palette colour coverage.

### Measured and rejected

- **Dithering.** Ordered Bayer (amplitude 16) at Balanced:
  motion1080 +16% size, mixed1080 +13%, ui1080 +75%, PSNR down
  in every case. Floyd–Steinberg error diffusion: motion1080
  +68%, smooth +344%. Dithering breaks flat runs, defeats the
  change threshold and flickers temporally; zero dithering
  stands at every preset.
- **Anisotropic (chroma-coarse) quantisation grid** (steps
  4/4/16 for R/G/B): motion1080 −2% at −1.2 dB, mixed1080 +5%,
  ui1080 −3% at −4.7 dB. The blue error costs more PSNR than
  the size saving is worth, and a better-fitting palette churns
  indices. Uniform step 4 stands. (Step 2 measured −1% on
  motion at the same PSNR but +4% on ui1080 and slower; step 8
  measured +24% on motion. Step 4 is the sweet spot.)
- **LZW early dictionary clear.** Capping the dictionary at
  1,023/2,047 entries (clearing before it fills, so codes stay
  shorter) measured +19%/+8% on motion1080: even on grainy
  content the long strings in a full 4,096-entry dictionary earn
  their 12-bit codes. Deferred clear (only when full) stands;
  `gifwrite.rs` is unchanged in this pass.
- **Splitting the dirty rectangle into row bands** (multiple
  sub-rectangle images per frame) still needs 0-delay sub-frames,
  which some GIF players clamp to 100 ms; transparent runs inside
  one bounding box already compress well. Not done.
- **Per-frame local palettes / palette segments.** Would need
  displayed-frame tracking in RGB instead of palette indices and
  a palette build per segment; the global palette with Lloyd
  refinement already recovers much of the small-palette loss.
  Deferred unless real-content quality at 63 colours disappoints.
- **Two-pass size-target mode.** No clean API shape yet (a target
  needs a user-facing size budget), and re-encoding at a stepped
  -down preset from the spool already exists at the session
  layer. Deferred.
- **Spatial blur/denoise and chroma subsampling** remain
  rejected: they soften text, the thing the encoder exists to
  keep crisp.

## First pass (summary)

- **Lossy colour quantisation** (`quant_step`): source colours
  snapped to a per-channel grid before palette building and
  indexing, so near-identical colours merge and slow gradient
  drift stops changing value every frame.
- **Change threshold against the displayed frame**: a pixel is
  redrawn only if its quantised colour differs from the colour
  currently on screen by more than the threshold; otherwise it
  stays transparent inside the dirty rectangle. Comparing
  against the displayed colour bounds the error and prevents
  drift. Frames where nothing exceeds the threshold coalesce.
- **Palette from a full-resolution histogram** of up to 16 evenly
  spaced frames (stride sampling could step over 1–2 px text
  strokes at 1080p), built as a popularity/median-cut hybrid:
  frequent colours reserved verbatim, remaining slots weighted
  median cut.
- **Colour table and LZW minimum code size fitted to content**:
  smallest power-of-two table holding palette plus transparent
  index.
- **Frame-rate caps with delay-preserving thinning**, error
  diffusion on the keep deadline.
- **Faster LZW**: flat `(prefix, byte)` dictionary with
  generation stamps (O(1) clear); GIF assembled in memory and
  written only on success, so cancelling leaves nothing behind.
- **Lower peak memory**: frames moved, not cloned; single-pass
  indexing/writing. Peak is roughly one BGRA copy of the take
  (~1.3 GB for 8 s of 1080p) plus the output GIF.

## Beta.5 rebalance

Hardware feedback on beta.4: Balanced/Sharp quality very good
but files larger than beta.3 (whose sizes were right); Small
quality unusable. Beta.3 thresholds (Sharp 5, Balanced 8/18,
Small 16/20) ghosted; beta.4 (0, 4/10, 8/12) fixed quality at
+13–15% on busy Balanced clips. Beta.5 sits between, chosen
from benchmark variant runs (`benchmark [clip] [preset]
[beta3|beta4|sharp,balanced,balanced-busy,small,small-busy]`;
historical variants also restore their Small palette):

- **Sharp 3** (beta.3 5, beta.4 0): beta.4 PSNR at beta.3
  sizes (geometric mean +0.5% vs beta.3, −0.8% vs beta.4).
  Threshold 2 saved almost nothing (mixed1080 unchanged);
  3 recovers most of the beta.4 growth there (−3.3%) while
  bounding any stale pixel to a perceptual difference of 3.
  Needs a hardware ghosting check, since 5 ghosted.
- **Balanced 4/14** (base unchanged, busy 10 → 14): base 6
  measured byte-identical to 4 on UI clips (quantisation step
  4 makes max-channel differences multiples of 4, so thresholds
  4–7 are the same test), so the beta.4 UI quality is kept
  exactly. Busy 14 keeps beta.4 PSNR (25.8/32.3/24.0 dB) at
  −3% vs beta.4, still +10–12% vs beta.3 on motion/mixed:
  threshold alone cannot return to beta.3 busy sizes without
  approaching the ghosting 18 (16 measured +6–7% vs beta.3 at
  −0.1 dB; rejected as too close to the ghosting value).
  Measured alternative if beta.3 busy sizes are mandatory:
  busy frame-rate cap 12 → 10 fps at threshold 14 gives
  motion1080 35,836 KiB / 25.7 dB and mixed1080 6,466 KiB /
  32.1 dB (below beta.3 sizes, near beta.4 PSNR) at a
  smoothness cost. Not taken: frame rate is visible quality
  the beta.4 test praised. Busy palette 63 → 31 was also
  measured and rejected (−27% size but −2.2 to −2.4 dB,
  visible banding territory).
- **Small 12/16, base palette 64 → 128** (busy palette stays
  64): Small was unusable at beta.4 despite the threshold cut,
  so the limit was palette/resolution, not threshold. Doubling
  the base palette (127 usable colours) gains +0.3–0.9 dB on
  UI/docs clips over beta.4 for +9–13% size there; busy clips
  keep 63 colours, where 127 measured +29–33% size for
  +1.6–2.0 dB — a real quality gain, rejected for now because
  it defeats Small's purpose and the beta.3 size target, but
  it is the lever to pull if busy Small still reads as garbage
  on hardware. Scale 1/2 → 5/8 was measured and rejected
  (+31–68% size, negligible scaled-PSNR gain). Small PSNR
  below is against the source box-downscaled with the
  encoder's own filter, so it excludes the resolution loss
  itself; text at half resolution remains Small's main cost.

Sizes in KiB / PSNR in dB, same machine and clips as the
benchmark below:

| Clip | Preset | Beta.3 | Beta.4 | Beta.5 |
|---|---|---:|---:|---:|
| terminal | Small | 14.6 / 47.6 | 14.6 / 47.6 | 16.4 / 48.1 |
| terminal | Balanced | 27.6 / 48.2 | 27.6 / 48.2 | 27.6 / 48.2 |
| terminal | Sharp | 27.6 / 48.2 | 27.6 / 48.2 | 27.6 / 48.2 |
| docs | Small | 479.2 / 36.4 | 492.6 / 37.3 | 554.5 / 38.2 |
| docs | Balanced | 1,375.8 / 42.1 | 1,410.0 / 42.2 | 1,410.0 / 42.2 |
| docs | Sharp | 1,411.9 / 42.2 | 1,430.7 / 42.3 | 1,424.2 / 42.2 |
| smooth | Small | 797.4 / 23.8 | 817.5 / 23.9 | 809.2 / 23.9 |
| smooth | Balanced | 2,628.8 / 23.9 | 2,709.5 / 24.0 | 2,690.1 / 24.0 |
| smooth | Sharp | 6,128.3 / 28.5 | 6,291.9 / 28.5 | 6,254.6 / 28.5 |
| ui1080 | Small | 1,106.6 / 35.5 | 1,162.5 / 36.4 | 1,261.3 / 36.7 |
| ui1080 | Balanced | 4,707.7 / 40.7 | 4,863.1 / 41.9 | 4,863.1 / 41.9 |
| ui1080 | Sharp | 6,382.8 / 41.8 | 6,397.7 / 41.9 | 6,364.6 / 41.9 |
| motion1080 | Small | 5,705.2 / 24.6 | 6,076.6 / 25.1 | 5,964.0 / 25.0 |
| motion1080 | Balanced | 36,998.0 / 25.5 | 42,731.2 / 25.8 | 41,625.8 / 25.8 |
| motion1080 | Sharp | 127,537.2 / 29.8 | 127,549.3 / 29.8 | 127,549.3 / 29.8 |
| mixed1080 | Small | 1,143.1 / 31.8 | 1,222.6 / 32.1 | 1,196.1 / 32.1 |
| mixed1080 | Balanced | 6,716.6 / 32.1 | 7,607.0 / 32.3 | 7,359.3 / 32.3 |
| mixed1080 | Sharp | 24,316.1 / 36.6 | 25,297.1 / 36.7 | 24,456.9 / 36.6 |

Geometric-mean size vs beta.3: Sharp +0.5%, Balanced +4.9%,
Small +8.6% (the palette doubling); vs beta.4: −0.8%, −1.1%,
+4.5%. PSNR matches beta.4 within 0.1 dB everywhere except
Small UI/docs, where it exceeds beta.4.

### Predicted final size from spool bytes

The while-recording estimate was raw spool bytes; the finished
GIF is usually much smaller. `Quality::predicted_gif_bytes`
(and `predicted_gif_ratio`) in `croploop-encode` multiply
spool bytes by a per-preset ratio calibrated as the geometric
mean of GIF/spool across the six benchmark clips at beta.5
settings (`BENCH_SPOOL=1` on the benchmark prints spool size
and ratio per clip; spool sizes: terminal 79.5 KiB, docs
1,043.5, smooth 13,009.8, ui1080 2,425.2, motion1080
377,517.7, mixed1080 82,847.2):

That beta.5 calibration table is historical — beta.6
recalibrated Small for its full-resolution preset and the
toolbar now shows a range, so the current values are:

| Preset | Ratio | Displayed range |
|---|---:|---:|
| Small | 0.27 | 0.07–1.20 |
| Balanced | 0.35 | 0.08–2.10 |
| Sharp | 0.62 | 0.29–2.70 |

(Historical beta.5 point ratios: Small 0.10, Balanced 0.35,
Sharp 0.62.)

The spread is the honest part: the lossless spool compresses
flat UI far better than GIF (ratio above 1 on docs/ui1080 at
Balanced/Sharp), while preset thinning and palette cuts put
busy content far below its spool.
Capture frame rate moves the ratio too (recording above the
preset cap grows the spool, not the GIF). The prediction is
therefore a labelled-approximate guide, typically within
about 3×, not a promise; it replaces a raw-spool figure that
was systematically several times too large on busy content.


### Beta.6: readable-quality floor, full-resolution Small

Beta.5 hardware test: Balanced/Sharp fine, but Make smaller
(Balanced → half-resolution Small, threshold 12/16, busy
palette 63) cut files by ~90% into ghosting, washed colours
and half resolution, and the Small preset was still garbage.
Beta.6 sets a quality floor for the smaller-file modes —
Small and both make-smaller copies (change threshold ≤6
base / ≤10 busy, palette ≥127 usable colours) — and pays
for size with frame rate instead. Balanced deliberately
sits outside that floor on busy content (63 colours,
threshold 14, 12 fps, unchanged from beta.5): it is the
default sharing preset, its busy settings roughly halve
motion files, and its quality was praised on hardware.
Sharp (threshold 3, 255 colours) meets the floor but is
not a smaller-file mode.

- **Small: full resolution**, palette 256/128, threshold 6/10
  perceptual, frame-rate cap 8 fps (busy 6). The busy cap is
  load-bearing: at 8 fps busy the 127-colour busy palette made
  mixed1080 larger than Balanced (7,582 vs 7,359 KiB); at
  6 fps it is 5,838 KiB. A 128 base palette was rejected
  (−9–11% size, −2 dB on UI clips). The busy cap is also
  proportional at low capture rates: the caps are calibrated
  at 10 fps capture and above, and below that they scale
  down with the capture rate (floored at half), so at the
  lowest offered rate, 5 fps, Small thins busy content to
  3 fps. Without that, neither Small's 6 fps busy cap nor
  Balanced's 12 fps cap thins a 5 fps take and Small's
  larger busy palette made it the larger file there
  (573,915 vs 459,511 bytes on the busy noise fixture);
  with it Small is 355,361 bytes, keeping the same 60% of
  frames it keeps at a 10 fps capture and staying inside
  the quality floor at every offered rate.
- **Make smaller, gentle** (same dimensions): palette 128/128,
  threshold 6/10, cap 8/5 fps (busy cap likewise
  proportional: 2.5 fps at a 5 fps capture, 324,089 bytes
  on the fixture above, so the copy stays smaller than a
  Small original at that rate too). **Half dimensions**:
  scale 1/2, palette 256/128, threshold 4/8, cap 15/12 fps.
  Both write a copy and keep the original.

Sizes in KiB / PSNR in dB (Half PSNR against the source
box-downscaled with the encoder's own filter):

| Clip | Small | Balanced | Gentle | Half |
|---|---:|---:|---:|---:|
| terminal | 26.6 / 48.2 | 27.6 / 48.2 | — | — |
| docs | 1,131.6 / 42.2 | 1,410.0 / 42.2 | 1,030.7 / 39.8 | 631.8 / 41.3 |
| smooth | 1,918.6 / 26.3 | 2,690.1 / 24.0 | — | — |
| ui1080 | 2,884.6 / 40.8 | 4,863.1 / 41.9 | 2,564.7 / 38.9 | 2,048.5 / 41.2 |
| motion1080 | 30,984.1 / 27.8 | 41,625.8 / 25.8 | 26,263.4 / 27.8 | 12,134.1 / 27.5 |
| mixed1080 | 5,837.8 / 34.3 | 7,359.3 / 32.3 | 4,950.7 / 34.3 | 2,384.7 / 34.3 |

Small is 0.59–0.96×
Balanced at equal-or-better PSNR except ui1080 (−1.1 dB);
Gentle is 0.53–0.73× Balanced and also saves ~9–15% against
a Small original; Half is 0.29–0.45× Balanced. The card's
estimates (~0.7× gentle, ~0.35× half, shown as ranges) sit
inside those measured spans; from a Small original it uses
~0.87× gentle (0.80–0.95× range) and ~0.5× half
(0.35–0.75×), and from a gentle copy ~0.58× half
(0.45–0.85×), covering the Small-relative spans above.

## Presets

| Knob | Small | Balanced (default) | Sharp |
|---|---|---|---|
| Scale | 1.0 (full size) | 1.0 | 1.0 |
| Palette cap (incl. transparent) | 256, busy 128 | 256, busy 64 | 256 |
| Quantisation step | 4 | 4 | 4 |
| Change threshold | 6 perceptual, busy 10 | 4 max-channel, busy 14 perceptual | 3 perceptual |
| Frame-rate cap | 8 fps, busy 6* | 15 fps, busy 12 | 30 fps |

\* Busy caps are calibrated at a 10 fps capture rate and
scale down in proportion below it (floored at half), so
Small's busy cap is 3 fps on a 5 fps capture; Balanced's
scaled busy cap (6 fps) stays above the capture rate, so
low-rate Balanced takes are not thinned. See the beta.6
section above.

Honest trade-offs: Small gives up frame rate (full resolution,
readable colours) — it is the sharing preset. Half dimensions
exist only as an explicitly labelled Make smaller copy.
Balanced keeps full resolution so text stays crisp; UI-like
content is encoded exactly as before, while video-like content
spends fidelity (63 colours, perceptual threshold 14, 12 fps)
to roughly halve file size. Sharp keeps the full frame rate
and near-lossless colour with a threshold of 3 (beta.5); on
motion content it remains large, because that is what maximum
fidelity costs.

Expected sizes from the beta.6 table above (8 s, 1920×1080@20):
UI scroll/text ≈ 2.9 MB Small / 4.9 MB Balanced / 6.4 MB Sharp;
static UI + moving inset ≈ 5.8 / 7.4 / 24 MB; full-frame motion
with grain ≈ 31 / 42 / 128 MB (Half copy ≈ 12 MB). The motion clip is deliberately
brutal (every pixel has ±6 grain and the whole frame moves);
real video is kinder, but full-frame 1080p motion in GIF is
inherently large and a half-dimensions copy (or a smaller region) is the answer
there.

## Benchmark

`cargo run --release -p croploop-encode --example benchmark`
(optional `[clip] [preset] [variant]` filters; variant is
`beta3`, `beta4` or explicit change thresholds, and
`BENCH_SPOOL=1` adds spool size and GIF/spool ratio per clip). Clips: 800×450 terminal/docs
(30 s @10 fps) and smooth (10 s @15 fps); 1920×1080 @20 fps, 8 s:
`ui1080` (docs page scroll with holds, header search caret,
moving cursor), `motion1080` (full-frame colour waves, moving
blobs, ±6 grain, moving caption card), `mixed1080` (static editor
UI, moving inset, typing line, progress bar, circling cursor).
1080p frames are generated on demand so the benchmark never holds
a whole clip next to the encoder's frame store; generation time
is therefore inside the measured encode time for those clips
(the same before and after, so comparisons are fair, but absolute
times overstate encode-only time, especially for motion).

PSNR is measured by decoding the GIF with a small benchmark-only
reader (self-tested against the encoder's LZW) and comparing
against the source frame shown at each decoded frame's start
time, subsampling pixels. Small is compared against the source
box-downscaled with the encoder's own filter. Note PSNR on
scrolling/thinned clips includes temporal lag, not just colour
error.

"Before" is the encoder at the start of the second pass,
re-measured on the same machine (it reproduced the first-pass
table exactly). Sizes in KiB; PSNR in dB (Balanced/Sharp only).

| Clip | Preset | Before | After | Change | PSNR before → after |
|---|---|---:|---:|---:|---|
| terminal | Small | 20.1 | 14.6 | −27% | — |
| terminal | Balanced | 27.6 | 27.6 | 0% | 48.2 → 48.2 |
| terminal | Sharp | 27.6 | 27.6 | 0% | 48.2 → 48.2 |
| docs | Small | 710.2 | 479.2 | −33% | — |
| docs | Balanced | 1,368.5 | 1,368.5 | 0% | 42.1 → 42.1 |
| docs | Sharp | 1,426.8 | 1,403.8 | −2% | 42.3 → 42.2 |
| smooth | Small | 1,432.2 | 797.1 | −44% | — |
| smooth | Balanced | 4,429.5 | 2,604.4 | −41% | 26.1 → 23.9 |
| smooth | Sharp | 6,353.3 | 6,186.4 | −3% | 28.2 → 28.5 |
| ui1080 | Small | 1,725.5 | 1,106.2 | −36% | — |
| ui1080 | Balanced | 4,715.5 | 4,735.4 | +0.4% | 40.7 → 40.7 |
| ui1080 | Sharp | 6,434.1 | 6,398.9 | −1% | 41.9 → 41.8 |
| motion1080 | Small | 15,060.8 | 5,676.0 | −62% | — |
| motion1080 | Balanced | 75,061.9 | 36,999.0 | −51% | 27.5 → 25.5 |
| motion1080 | Sharp | 131,481.3 | 127,131.9 | −3% | 29.5 → 29.8 |
| mixed1080 | Small | 2,940.6 | 1,133.8 | −61% | — |
| mixed1080 | Balanced | 13,380.4 | 6,799.5 | −49% | 33.9 → 32.0 |
| mixed1080 | Sharp | 25,392.6 | 23,971.7 | −6% | 36.2 → 36.6 |

Reading the results:

- Balanced video-like content roughly halves again
  (motion1080 −51%, mixed1080 −49%, smooth −41%) at 1.9–2.2 dB
  PSNR cost, while Balanced UI content is unchanged
  (terminal/docs identical, ui1080 +0.4% at the same PSNR; the
  small ui1080 shift is the pre-thinning histogram sampling
  slightly different frames).
- Small is −27% to −62% everywhere, at 960×540 for 1080p input.
- Sharp is slightly smaller and slightly higher-PSNR on busy
  content, essentially unchanged on UI.
- Encode times (same machine, generation included at 1080p)
  improved on the busy clips that dominate the stop tail:
  motion1080 Balanced 16.3 s → 13.8 s, mixed1080 Balanced
  6.1 s → 5.4 s, smooth Balanced 1.4 s → 1.3 s. UI clips are
  within noise of before.

## Limitations

- Synthetic clips only. Real-content size/quality needs
  re-measuring on hardware; the motion clip's grain is harsher
  than typical screen content and kinder than a noisy camera
  feed. In particular the busy threshold (18 perceptual) and
  63-entry busy palette need eyeballs on real video-like takes:
  gradient banding, threshold ghosting on slow fades, and text
  over video are the risks PSNR cannot settle.
- The busy gate is a step change: content just over 16,384
  distinct quantised colours (e.g. UI over a photographic
  wallpaper) gets the 63-entry palette, perceptual threshold and
  12 fps cap at Balanced. The benchmark separation (under 6k vs
  over 90k) suggests real UI usually stays well under, but this
  needs confirming on real takes.
- PSNR is a proxy. Text readability at 100% zoom and scroll
  smoothness at the 12 fps busy cap need eyeballs on real clips.
- Peak memory is still roughly one BGRA copy of the take
  (~1.3 GB for 8 s of 1080p) plus the output GIF. Lloyd
  refinement adds only histogram-sized scratch (assignment is
  stride-subsampled to ~50k entries).

Beta.4 ghosting fix: thresholds lowered (Sharp 5→0,
Balanced 8/18→4/10, Small 16/20→8/12). Benchmark cost:
Sharp ≤+4%, Balanced busy motion/mixed +13–15%, Small +3–7%
on 1080p clips; terminal unchanged. Beta.5 then rebalanced
between beta.3 and beta.4; see the beta.5 section above.
