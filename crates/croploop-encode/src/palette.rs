//! Shared-palette construction and nearest-colour mapping, zero
//! dithering.
//!
//! Colours are first snapped to a quantisation grid (`quant_step`
//! per channel; see `EncoderSettings`). The palette is built from a
//! full-resolution histogram of sampled frames over that grid, so
//! rare-but-important colours (text foreground on a mostly-video
//! frame) are actually seen — the previous stride sampling could
//! step over 1–2 px text strokes entirely at 1080p.
//!
//! Palette construction is a popularity/median-cut hybrid:
//! frequent colours (flat UI, text, backgrounds) are reserved
//! verbatim, and the remaining slots are filled by weighted median
//! cut over the rest. Pure population-weighted median cut starves
//! rare text colours when video fills most of the frame; pure
//! popularity wastes slots on gradient bins. The hybrid protects
//! text crispness while still covering gradients. When the palette
//! is small relative to the colour population (busy content), the
//! median cut splits by weighted variance and the result is
//! refined with a few Lloyd (k-means) iterations, reserved colours
//! held fixed; measured on the benchmark this both shrinks motion
//! files and raises PSNR at a 63-entry palette. On UI-like content
//! refinement is skipped: a more exact palette there only adds
//! index churn (measured larger files for a small PSNR gain).

/// One RGB colour.
pub type Rgb = [u8; 3];

/// Quantisation grid: `step` is a power of two (2, 4, 8 or 16),
/// giving `256 / step` bins per channel. A colour maps to a bin by
/// dropping low bits; the bin's representative colour is its centre.
#[derive(Debug, Clone, Copy)]
pub struct QuantGrid {
    pub step: u8,
    shift: u32,
    pub bins_per_channel: usize,
}

impl QuantGrid {
    pub fn new(step: u8) -> Option<Self> {
        if !matches!(step, 2 | 4 | 8 | 16) {
            return None;
        }
        Some(Self {
            step,
            shift: step.trailing_zeros(),
            bins_per_channel: 256 / usize::from(step),
        })
    }

    /// Flat bin index for an RGB colour.
    #[inline]
    pub fn bin(&self, rgb: Rgb) -> usize {
        let b = self.bins_per_channel;
        (((usize::from(rgb[0]) >> self.shift) * b) + (usize::from(rgb[1]) >> self.shift)) * b
            + (usize::from(rgb[2]) >> self.shift)
    }

    /// Representative (centre) colour of a bin.
    pub fn bin_color(&self, bin: usize) -> Rgb {
        let b = self.bins_per_channel;
        let (r, g, bl) = (bin / (b * b), (bin / b) % b, bin % b);
        let centre = |v: usize| ((v << self.shift) + usize::from(self.step) / 2).min(255) as u8;
        [centre(r), centre(g), centre(bl)]
    }

    /// Quantised colour for a source colour.
    #[inline]
    pub fn quantize(&self, rgb: Rgb) -> Rgb {
        let mask = !(self.step - 1);
        let half = self.step / 2;
        [
            (rgb[0] & mask).saturating_add(half),
            (rgb[1] & mask).saturating_add(half),
            (rgb[2] & mask).saturating_add(half),
        ]
    }

    /// Snap an arbitrary colour (e.g. a median-cut average) onto
    /// the grid, so palette entries are colours the quantiser can
    /// actually produce. That makes the change-threshold comparison
    /// exact for pixels already showing their quantised colour.
    pub fn snap(&self, rgb: Rgb) -> Rgb {
        self.quantize(rgb)
    }

    pub fn bin_count(&self) -> usize {
        self.bins_per_channel.pow(3)
    }
}

/// Histogram over the quantisation grid.
pub struct Histogram {
    pub grid: QuantGrid,
    counts: Vec<u32>,
    pub total: u64,
}

impl Histogram {
    pub fn new(grid: QuantGrid) -> Self {
        Self {
            grid,
            counts: vec![0; grid.bin_count()],
            total: 0,
        }
    }

    /// Add one BGRA frame, full resolution.
    pub fn add_bgra(&mut self, bgra: &[u8]) {
        let shift = self.grid.shift;
        let b = self.grid.bins_per_channel;
        for px in bgra.as_chunks::<4>().0 {
            let bin = (((usize::from(px[2]) >> shift) * b) + (usize::from(px[1]) >> shift)) * b
                + (usize::from(px[0]) >> shift);
            self.counts[bin] += 1;
        }
        self.total += (bgra.len() / 4) as u64;
    }

    /// Non-zero entries as (colour, count), in bin order.
    pub fn entries(&self) -> Vec<(Rgb, u64)> {
        self.counts
            .iter()
            .enumerate()
            .filter(|(_, &c)| c > 0)
            .map(|(bin, &c)| (self.grid.bin_color(bin), u64::from(c)))
            .collect()
    }
}

struct ColorBox {
    colors: Vec<(Rgb, u64)>,
    weight: u64,
}

impl ColorBox {
    fn new(colors: Vec<(Rgb, u64)>) -> Self {
        let weight = colors.iter().map(|&(_, c)| c).sum();
        Self { colors, weight }
    }

    fn widest_channel(&self) -> (usize, u8) {
        let mut lo = [255u8; 3];
        let mut hi = [0u8; 3];
        for (c, _) in &self.colors {
            for ch in 0..3 {
                lo[ch] = lo[ch].min(c[ch]);
                hi[ch] = hi[ch].max(c[ch]);
            }
        }
        let mut best = (0usize, 0u8);
        for ch in 0..3 {
            let range = hi[ch] - lo[ch];
            if range > best.1 {
                best = (ch, range);
            }
        }
        best
    }

    /// Weighted per-channel SSE about the mean, with the luma-ish
    /// channel weights used for nearest-colour mapping. Splitting
    /// the box/channel with the largest SSE targets the error the
    /// palette actually contributes, unlike range, which a single
    /// outlier colour can dominate.
    fn weighted_sse(&self) -> [f64; 3] {
        const W: [f64; 3] = [3.0, 4.0, 2.0];
        let n = self.weight.max(1) as f64;
        let mut sum = [0f64; 3];
        let mut sumsq = [0f64; 3];
        for (c, count) in &self.colors {
            let w = *count as f64;
            for ch in 0..3 {
                let v = f64::from(c[ch]);
                sum[ch] += v * w;
                sumsq[ch] += v * v * w;
            }
        }
        let mut sse = [0f64; 3];
        for ch in 0..3 {
            sse[ch] = (sumsq[ch] - sum[ch] * sum[ch] / n).max(0.0) * W[ch];
        }
        sse
    }

    fn average(&self) -> Rgb {
        let n = self.weight.max(1);
        let mut sum = [0u64; 3];
        for (c, count) in &self.colors {
            for ch in 0..3 {
                sum[ch] += u64::from(c[ch]) * count;
            }
        }
        [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]
    }
}

/// Lloyd (k-means) refinement of the non-reserved palette entries:
/// assign each histogram colour to its nearest palette entry
/// (weighted distance), then move each non-reserved entry to the
/// weighted centroid of its assigned colours, snapped to the grid.
/// Reserved colours (the first `fixed` entries) never move, so
/// exact text/UI colours stay exact. Three iterations; assignment
/// is stride-subsampled to ~50k histogram entries so the cost stays
/// bounded even for a fine quantisation grid.
fn refine_palette(palette: &mut [Rgb], fixed: usize, entries: &[(Rgb, u64)], grid: QuantGrid) {
    if palette.len() <= fixed {
        return;
    }
    let stride = entries.len().div_ceil(50_000).max(1);
    for _ in 0..3 {
        let mut sums = vec![[0f64; 3]; palette.len()];
        let mut weights = vec![0f64; palette.len()];
        for &(color, count) in entries.iter().step_by(stride) {
            let mut best = 0usize;
            let mut best_dist = i32::MAX;
            for (i, p) in palette.iter().enumerate() {
                let dr = i32::from(color[0]) - i32::from(p[0]);
                let dg = i32::from(color[1]) - i32::from(p[1]);
                let db = i32::from(color[2]) - i32::from(p[2]);
                let dist = 3 * dr * dr + 4 * dg * dg + 2 * db * db;
                if dist < best_dist {
                    best_dist = dist;
                    best = i;
                }
            }
            let w = count as f64;
            for ch in 0..3 {
                sums[best][ch] += f64::from(color[ch]) * w;
            }
            weights[best] += w;
        }
        for i in fixed..palette.len() {
            if weights[i] > 0.0 {
                palette[i] = grid.snap(sums[i].map(|s| (s / weights[i]).round() as u8));
            }
        }
    }
}

/// Build a palette of at most `max_colors` entries from histogram
/// entries. If the content already fits, its colours are used
/// verbatim (near-lossless for flat UI at the quantisation grid).
pub fn build_palette(entries: &[(Rgb, u64)], max_colors: usize, grid: QuantGrid) -> Vec<Rgb> {
    if entries.is_empty() || max_colors == 0 {
        return vec![[0, 0, 0]];
    }
    if entries.len() <= max_colors {
        let mut palette: Vec<Rgb> = entries.iter().map(|&(c, _)| c).collect();
        palette.sort_unstable();
        palette.dedup();
        return palette;
    }

    let total: u64 = entries.iter().map(|&(_, c)| c).sum();
    // Reserve frequent colours verbatim: flat backgrounds, text and
    // UI accents. Threshold is low (0.02% of sampled pixels) so a
    // text colour in a mostly-video frame still qualifies, and the
    // cap (a third of the palette) leaves median cut room to cover
    // gradients. Gradient bins are individually rare, so they
    // rarely take reserved slots.
    let mut by_count: Vec<(Rgb, u64)> = entries.to_vec();
    by_count.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let reserve_cap = (max_colors / 3).max(1);
    let reserve_min = (total / 5000).max(1);
    let mut palette: Vec<Rgb> = Vec::new();
    let mut reserved: std::collections::HashSet<Rgb> = std::collections::HashSet::new();
    for &(color, count) in &by_count {
        if palette.len() >= reserve_cap || count < reserve_min {
            break;
        }
        palette.push(color);
        reserved.insert(color);
    }

    // Weighted median cut over everything not reserved.
    let rest: Vec<(Rgb, u64)> = entries
        .iter()
        .copied()
        .filter(|(c, _)| !reserved.contains(c))
        .collect();
    let slots = max_colors - palette.len();
    // Variance splitting + Lloyd refinement only when the palette
    // is small relative to the colour population (busy content or
    // a small preset palette); see the module docs.
    let refine = entries.len() > 16_384 || max_colors <= 64;
    if !rest.is_empty() && slots > 0 {
        let mut boxes: Vec<ColorBox> = vec![ColorBox::new(rest)];
        while boxes.len() < slots {
            // Split the box with the largest population x range, or
            // (refining) the largest weighted SSE.
            let mut split_idx: Option<usize> = None;
            let mut split_score = 0f64;
            for (i, b) in boxes.iter().enumerate() {
                if b.colors.len() < 2 {
                    continue;
                }
                let score = if refine {
                    b.weighted_sse().iter().sum()
                } else {
                    let (_, range) = b.widest_channel();
                    if range == 0 {
                        continue;
                    }
                    b.weight as f64 * f64::from(range)
                };
                if score > split_score {
                    split_score = score;
                    split_idx = Some(i);
                }
            }
            let Some(idx) = split_idx else { break };
            let mut b = boxes.swap_remove(idx);
            let channel = if refine {
                let sse = b.weighted_sse();
                (0..3).max_by(|&a, &c| sse[a].total_cmp(&sse[c])).unwrap()
            } else {
                b.widest_channel().0
            };
            b.colors.sort_unstable_by_key(|&(c, _)| c[channel]);
            // Split at the weighted median, keeping both halves
            // non-empty.
            let half = b.weight / 2;
            let mut acc = 0u64;
            let mut mid = b.colors.len() - 1;
            for (i, &(_, count)) in b.colors.iter().enumerate() {
                acc += count;
                if acc >= half {
                    mid = (i + 1).clamp(1, b.colors.len() - 1);
                    break;
                }
            }
            let upper = b.colors.split_off(mid);
            boxes.push(ColorBox::new(b.colors));
            boxes.push(ColorBox::new(upper));
        }
        for b in &boxes {
            palette.push(grid.snap(b.average()));
        }
    }
    if refine {
        refine_palette(&mut palette, reserved.len(), entries, grid);
    }
    palette.sort_unstable();
    palette.dedup();
    palette.truncate(max_colors);
    palette
}

/// Nearest-colour mapper over the quantisation grid, zero
/// dithering. The cache is indexed by grid bin, so mapping is one
/// array lookup per pixel after the first pixel of each bin.
pub struct NearestColor {
    palette: Vec<Rgb>,
    grid: QuantGrid,
    cache: Vec<i16>,
}

impl NearestColor {
    pub fn new(palette: Vec<Rgb>, grid: QuantGrid) -> Self {
        Self {
            cache: vec![-1; grid.bin_count()],
            palette,
            grid,
        }
    }

    pub fn palette(&self) -> &[Rgb] {
        &self.palette
    }

    /// Map a source colour to a palette index, returning the
    /// quantised colour alongside (the change-threshold check
    /// compares it against the displayed colour).
    #[inline]
    pub fn map(&mut self, rgb: Rgb) -> (u8, Rgb) {
        let bin = self.grid.bin(rgb);
        let cached = self.cache[bin];
        let quantized = self.grid.quantize(rgb);
        if cached >= 0 {
            return (cached as u8, quantized);
        }
        let mut best = 0usize;
        let mut best_dist = i32::MAX;
        for (i, p) in self.palette.iter().enumerate() {
            // Weighted squared distance (luma-ish weights).
            let dr = i32::from(quantized[0]) - i32::from(p[0]);
            let dg = i32::from(quantized[1]) - i32::from(p[1]);
            let db = i32::from(quantized[2]) - i32::from(p[2]);
            let dist = 3 * dr * dr + 4 * dg * dg + 2 * db * db;
            if dist < best_dist {
                best_dist = dist;
                best = i;
                if dist == 0 {
                    break;
                }
            }
        }
        self.cache[bin] = best as i16;
        (best as u8, quantized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(step: u8) -> QuantGrid {
        QuantGrid::new(step).unwrap()
    }

    #[test]
    fn quant_grid_snaps_and_bins() {
        let g = grid(4);
        assert_eq!(g.quantize([0, 31, 255]), [2, 30, 254]);
        assert_eq!(
            g.bin_color(g.bin([10, 100, 200])),
            g.quantize([10, 100, 200])
        );
        assert!(QuantGrid::new(3).is_none());
        assert!(QuantGrid::new(1).is_none());
    }

    #[test]
    fn exact_colors_used_verbatim_when_they_fit() {
        let entries = vec![([10, 0, 0], 5), ([0, 20, 0], 3), ([0, 0, 30], 1)];
        let pal = build_palette(&entries, 255, grid(4));
        assert_eq!(pal.len(), 3);
        assert!(pal.contains(&[10, 0, 0]));
    }

    #[test]
    fn palette_caps_and_reserves_frequent_colors() {
        // A gradient cloud plus one frequent text colour and one
        // rare-but-present accent. The frequent colour must survive
        // verbatim; the palette must respect the cap.
        let mut entries: Vec<(Rgb, u64)> = Vec::new();
        for r in (0..=255).step_by(8) {
            for g in (0..=255).step_by(8) {
                entries.push(([r as u8, g as u8, 128], 10));
            }
        }
        entries.push(([250, 250, 250], 1_000_000));
        let pal = build_palette(&entries, 64, grid(4));
        assert!(pal.len() <= 64);
        assert!(pal.len() > 40);
        assert!(pal.contains(&[250, 250, 250]), "text colour reserved");
    }

    #[test]
    fn histogram_counts_bgra() {
        let mut hist = Histogram::new(grid(4));
        // Two red pixels, one blue (BGRA order).
        hist.add_bgra(&[0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255]);
        assert_eq!(hist.total, 3);
        let entries = hist.entries();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&([254, 2, 2], 2)));
    }

    #[test]
    fn nearest_color_maps_exact_and_close() {
        let mut mapper = NearestColor::new(vec![[0, 0, 0], [254, 254, 254], [254, 2, 2]], grid(4));
        assert_eq!(mapper.map([0, 0, 0]).0, 0);
        assert_eq!(mapper.map([250, 250, 250]).0, 1);
        assert_eq!(mapper.map([240, 10, 10]).0, 2);
        // Cache consistency.
        assert_eq!(mapper.map([240, 10, 10]).0, 2);
    }
}
