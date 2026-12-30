//! QOI (Quite OK Image, qoiformat.org) encode/decode for RGB
//! crops, ported from the Spike 4 prototype (`spool.py`). Alpha is
//! not stored: screen captures are opaque.

/// Encode tightly packed RGB (`width * height * 3` bytes).
pub fn qoi_encode(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    debug_assert_eq!(rgb.len(), (width * height * 3) as usize);
    let mut out = Vec::with_capacity(rgb.len() / 2 + 22);
    out.extend_from_slice(b"qoif");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[3, 0]); // channels=RGB, colorspace=sRGB
    let mut index = [[0u8; 3]; 64];
    let mut prev = [0u8; 3];
    let mut run: u8 = 0;
    let pixels: Vec<[u8; 3]> = (0..rgb.len() / 3)
        .map(|i| [rgb[3 * i], rgb[3 * i + 1], rgb[3 * i + 2]])
        .collect();
    for (i, &cur) in pixels.iter().enumerate() {
        if cur == prev {
            run += 1;
            if run == 62 || i == pixels.len() - 1 {
                out.push(0xc0 | (run - 1));
                run = 0;
            }
            continue;
        }
        if run > 0 {
            out.push(0xc0 | (run - 1));
            run = 0;
        }
        let slot =
            (usize::from(cur[0]) * 3 + usize::from(cur[1]) * 5 + usize::from(cur[2]) * 7 + 11) % 64;
        if index[slot] == cur {
            out.push(slot as u8);
        } else {
            index[slot] = cur;
            let dr = i16::from(cur[0]) - i16::from(prev[0]);
            let dg = i16::from(cur[1]) - i16::from(prev[1]);
            let db = i16::from(cur[2]) - i16::from(prev[2]);
            if (-2..=1).contains(&dr) && (-2..=1).contains(&dg) && (-2..=1).contains(&db) {
                out.push(
                    0x40 | (((dr + 2) as u8) << 4) | (((dg + 2) as u8) << 2) | ((db + 2) as u8),
                );
            } else if (-32..=31).contains(&dg)
                && (-8..=7).contains(&(dr - dg))
                && (-8..=7).contains(&(db - dg))
            {
                out.push(0x80 | ((dg + 32) as u8));
                out.push((((dr - dg + 8) as u8) << 4) | ((db - dg + 8) as u8));
            } else {
                out.push(0xfe);
                out.extend_from_slice(&cur);
            }
        }
        prev = cur;
    }
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    out
}

/// Decode QOI data. Returns `(width, height, rgb)`, or `None` on
/// malformed input (recovery treats that as end of readable spool).
pub fn qoi_decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if data.len() < 22 || &data[0..4] != b"qoif" {
        return None;
    }
    let width = u32::from_be_bytes(data[4..8].try_into().ok()?);
    let height = u32::from_be_bytes(data[8..12].try_into().ok()?);
    let count = (width as usize).checked_mul(height as usize)?;
    let mut rgb = vec![0u8; count.checked_mul(3)?];
    let mut index = [[0u8; 3]; 64];
    let mut prev = [0u8; 3];
    let end = data.len() - 8;
    let mut pos = 14usize;
    let mut i = 0usize;
    while pos < end && i < count {
        let b = data[pos];
        pos += 1;
        if b == 0xfe {
            if pos + 3 > end {
                return None;
            }
            prev = [data[pos], data[pos + 1], data[pos + 2]];
            pos += 3;
            rgb[i * 3..i * 3 + 3].copy_from_slice(&prev);
            i += 1;
        } else if b & 0xc0 == 0xc0 {
            let run = usize::from(b & 0x3f) + 1;
            if i + run > count {
                return None;
            }
            for _ in 0..run {
                rgb[i * 3..i * 3 + 3].copy_from_slice(&prev);
                i += 1;
            }
            continue; // run does not update the index
        } else if b & 0xc0 == 0x00 {
            prev = index[usize::from(b & 0x3f)];
            rgb[i * 3..i * 3 + 3].copy_from_slice(&prev);
            i += 1;
            continue;
        } else if b & 0xc0 == 0x40 {
            prev = [
                prev[0].wrapping_add(((b >> 4) & 3).wrapping_sub(2)),
                prev[1].wrapping_add(((b >> 2) & 3).wrapping_sub(2)),
                prev[2].wrapping_add((b & 3).wrapping_sub(2)),
            ];
            rgb[i * 3..i * 3 + 3].copy_from_slice(&prev);
            i += 1;
        } else {
            // 0x80 luma
            if pos >= end {
                return None;
            }
            let dg = i16::from(b & 0x3f) - 32;
            let b2 = data[pos];
            pos += 1;
            let dr = dg + i16::from(b2 >> 4) - 8;
            let db = dg + i16::from(b2 & 0x0f) - 8;
            prev = [
                (i16::from(prev[0]) + dr) as u8,
                (i16::from(prev[1]) + dg) as u8,
                (i16::from(prev[2]) + db) as u8,
            ];
            rgb[i * 3..i * 3 + 3].copy_from_slice(&prev);
            i += 1;
        }
        let slot =
            (usize::from(prev[0]) * 3 + usize::from(prev[1]) * 5 + usize::from(prev[2]) * 7 + 11)
                % 64;
        index[slot] = prev;
    }
    if i != count {
        return None;
    }
    Some((width, height, rgb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qoi_round_trips() {
        // Gradient + flat run + repeats, exercising all op types.
        let (w, h) = (64u32, 32u32);
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                if y < 4 {
                    rgb.extend_from_slice(&[13, 17, 23]);
                } else {
                    rgb.extend_from_slice(&[(x * 4) as u8, (y * 8) as u8, ((x + y) * 2) as u8]);
                }
            }
        }
        let encoded = qoi_encode(&rgb, w, h);
        let (dw, dh, decoded) = qoi_decode(&encoded).unwrap();
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgb);
        assert!(qoi_decode(&encoded[..10]).is_none());
        assert!(qoi_decode(b"not qoi at all......").is_none());
    }
}
