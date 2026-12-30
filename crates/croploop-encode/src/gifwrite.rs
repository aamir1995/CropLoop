//! Minimal GIF89a writer: global palette sized to the content,
//! sub-rectangle frames, transparency, disposal method 1 (do not
//! dispose).
//!
//! The colour table is the smallest power of two that holds the
//! palette plus the transparent index, and the LZW minimum code
//! size follows it. A flat UI clip with ~40 colours therefore uses
//! a 64-entry table and 6-bit minimum codes instead of always
//! paying for 256 entries and 8-bit codes — a large saving on
//! exactly the clips CropLoop is for, at no quality cost.

use std::io::Write;

use crate::EncodeError;

/// One indexed sub-rectangle frame.
pub struct GifFrame<'a> {
    pub indices: &'a [u8],
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub delay_cs: u32,
    pub transparent_index: Option<u8>,
    /// LZW minimum code size; must cover every index used
    /// (including the transparent index). 2..=8.
    pub min_code_size: u8,
}

/// Smallest GIF colour-table size (power of two, at least 2) that
/// holds `entries` indices, and the LZW minimum code size for it.
pub fn table_size(entries: usize) -> (usize, u8) {
    let mut size = 2usize;
    let mut bits = 1u8;
    while size < entries {
        size *= 2;
        bits += 1;
    }
    // GIF minimum code size is at least 2 even for a 2-entry table.
    (size, bits.max(2))
}

/// GIF LZW compressor with a reusable dictionary.
///
/// The dictionary is a flat `(prefix, next_byte)` table with
/// generation stamps, so clearing it is O(1) instead of a hash-map
/// rebuild. At 1080p the previous `HashMap` dictionary was the
/// encode bottleneck on motion content.
pub struct LzwCompressor {
    /// code for (prefix << 8 | byte), valid when gen matches.
    table: Vec<i32>,
    gen: Vec<u32>,
    cur_gen: u32,
}

impl Default for LzwCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl LzwCompressor {
    pub fn new() -> Self {
        Self {
            table: vec![-1; 4096 * 256],
            gen: vec![0; 4096 * 256],
            cur_gen: 1,
        }
    }

    fn clear(&mut self) {
        self.cur_gen += 1;
        if self.cur_gen == u32::MAX {
            self.gen.iter_mut().for_each(|g| *g = 0);
            self.cur_gen = 1;
        }
    }

    /// Compress palette indices with the given minimum code size.
    pub fn compress(&mut self, indices: &[u8], min_code_size: u8) -> Vec<u8> {
        let min_code = u32::from(min_code_size.clamp(2, 8));
        let clear: u32 = 1 << min_code;
        let eoi: u32 = clear + 1;
        let mut out: Vec<u8> = Vec::with_capacity(indices.len() / 2);
        let mut bitbuf: u32 = 0;
        let mut bitlen: u32 = 0;
        let mut emit = |code: u32, size: u32, out: &mut Vec<u8>| {
            bitbuf |= code << bitlen;
            bitlen += size;
            while bitlen >= 8 {
                out.push((bitbuf & 0xff) as u8);
                bitbuf >>= 8;
                bitlen -= 8;
            }
        };

        self.clear();
        let mut next_code = eoi + 1;
        let mut code_size = min_code + 1;
        emit(clear, code_size, &mut out);
        let mut prefix: Option<u32> = None;
        for &px in indices {
            let Some(p) = prefix else {
                prefix = Some(u32::from(px));
                continue;
            };
            let key = ((p as usize) << 8) | usize::from(px);
            if self.gen[key] == self.cur_gen {
                prefix = Some(self.table[key] as u32);
                continue;
            }
            emit(p, code_size, &mut out);
            if next_code < 4096 {
                self.table[key] = next_code as i32;
                self.gen[key] = self.cur_gen;
                next_code += 1;
                if next_code > (1 << code_size) && code_size < 12 {
                    code_size += 1;
                }
            } else {
                emit(clear, code_size, &mut out);
                self.clear();
                next_code = eoi + 1;
                code_size = min_code + 1;
            }
            prefix = Some(u32::from(px));
        }
        if let Some(p) = prefix {
            emit(p, code_size, &mut out);
        }
        emit(eoi, code_size, &mut out);
        if bitlen > 0 {
            out.push((bitbuf & 0xff) as u8);
        }
        out
    }
}

/// GIF LZW compression of palette indices (minimum code size 8).
/// Kept for compatibility; the encoder uses [`LzwCompressor`]
/// with a content-sized minimum code.
pub fn lzw_compress(indices: &[u8]) -> Vec<u8> {
    LzwCompressor::new().compress(indices, 8)
}

fn write_sub_blocks<W: Write>(out: &mut W, data: &[u8]) -> Result<(), EncodeError> {
    for chunk in data.chunks(255) {
        out.write_all(&[chunk.len() as u8])?;
        out.write_all(chunk)?;
    }
    out.write_all(&[0])?;
    Ok(())
}

/// Counting writer so stats report exact bytes written.
pub struct CountingWriter<W: Write> {
    inner: W,
    pub bytes: u64,
}

impl<W: Write> CountingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, bytes: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Write header + global palette (sized to `palette`, padded with
/// black to a power of two) + loop extension. Returns the LZW
/// minimum code size frames should use; callers must leave room in
/// `palette` for the transparent index if they use one.
pub fn write_header<W: Write>(
    out: &mut W,
    width: u16,
    height: u16,
    palette: &[[u8; 3]],
) -> Result<u8, EncodeError> {
    let (size, min_code) = table_size(palette.len());
    out.write_all(b"GIF89a")?;
    out.write_all(&width.to_le_bytes())?;
    out.write_all(&height.to_le_bytes())?;
    // Global colour table, 8-bit colour resolution, size in low bits.
    let size_bits = (size.trailing_zeros() - 1) as u8;
    out.write_all(&[0xf0 | size_bits, 0, 0])?;
    for rgb in palette {
        out.write_all(rgb)?;
    }
    for _ in palette.len()..size {
        out.write_all(&[0, 0, 0])?;
    }
    // NETSCAPE2.0 looping, loop count 0 = forever.
    out.write_all(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00")?;
    Ok(min_code)
}

fn write_gce_and_image<W: Write>(
    out: &mut W,
    frame: &GifFrame<'_>,
    delay_cs: u16,
    lzw: &mut LzwCompressor,
) -> Result<(), EncodeError> {
    let transp = frame.transparent_index;
    // Disposal method 1 (do not dispose) in bits 2..4.
    let packed = (1 << 2) | u8::from(transp.is_some());
    out.write_all(&[0x21, 0xf9, 0x04, packed])?;
    out.write_all(&delay_cs.to_le_bytes())?;
    out.write_all(&[transp.unwrap_or(0), 0])?;
    out.write_all(&[0x2c])?;
    out.write_all(&frame.x.to_le_bytes())?;
    out.write_all(&frame.y.to_le_bytes())?;
    out.write_all(&frame.width.to_le_bytes())?;
    out.write_all(&frame.height.to_le_bytes())?;
    out.write_all(&[0, frame.min_code_size])?; // no local table
    write_sub_blocks(out, &lzw.compress(frame.indices, frame.min_code_size))?;
    Ok(())
}

/// Write one frame, splitting delays over the u16 GIF limit into
/// the frame itself plus 1×1 fully-transparent hold frames.
pub fn write_frame<W: Write>(
    out: &mut W,
    frame: &GifFrame<'_>,
    lzw: &mut LzwCompressor,
) -> Result<(), EncodeError> {
    let mut remaining = frame.delay_cs.max(2);
    let first = remaining.min(u32::from(u16::MAX)) as u16;
    write_gce_and_image(out, frame, first, lzw)?;
    remaining -= u32::from(first);
    let hold_index = [frame.transparent_index.unwrap_or(0)];
    while remaining > 0 {
        let delay = remaining.min(u32::from(u16::MAX)) as u16;
        let hold = GifFrame {
            indices: &hold_index,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            delay_cs: u32::from(delay),
            transparent_index: frame.transparent_index,
            min_code_size: frame.min_code_size,
        };
        write_gce_and_image(out, &hold, delay, lzw)?;
        remaining -= u32::from(delay);
    }
    Ok(())
}

pub fn write_trailer<W: Write>(out: &mut W) -> Result<(), EncodeError> {
    out.write_all(&[0x3b])?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference LZW decoder for round-trip tests. The decoder's
    /// dictionary lags the encoder's by one entry, so it widens
    /// codes one entry earlier (`next == 1 << code_size`).
    fn lzw_decode(min_code: u8, data: &[u8], expected: usize) -> Vec<u8> {
        let clear = 1u32 << min_code;
        let eoi = clear + 1;
        let mut prefix = vec![0u32; 4096];
        let mut suffix = vec![0u8; 4096];
        let mut out = Vec::with_capacity(expected);
        let mut bitpos = 0usize;
        let mut read_code = |size: u32| -> Option<u32> {
            let mut val = 0u32;
            for i in 0..size {
                let p = bitpos + i as usize;
                if p / 8 >= data.len() {
                    return None;
                }
                val |= u32::from((data[p / 8] >> (p % 8)) & 1) << i;
            }
            bitpos += size as usize;
            Some(val)
        };
        let mut code_size = u32::from(min_code) + 1;
        let mut next = eoi + 1;
        let mut prev: Option<u32> = None;
        let mut stack: Vec<u8> = Vec::new();
        while let Some(code) = read_code(code_size) {
            if code == clear {
                code_size = u32::from(min_code) + 1;
                next = eoi + 1;
                prev = None;
                continue;
            }
            if code == eoi {
                break;
            }
            let first;
            if code < next {
                let mut c = code;
                while c >= clear {
                    stack.push(suffix[c as usize]);
                    c = prefix[c as usize];
                }
                first = c as u8;
                stack.push(first);
                stack.reverse();
            } else if let Some(p) = prev {
                let mut c = p;
                while c >= clear {
                    stack.push(suffix[c as usize]);
                    c = prefix[c as usize];
                }
                first = c as u8;
                stack.push(first);
                stack.reverse();
                stack.push(first);
            } else {
                break;
            }
            out.extend_from_slice(&stack);
            stack.clear();
            if let Some(p) = prev {
                if next < 4096 {
                    prefix[next as usize] = p;
                    suffix[next as usize] = first;
                    next += 1;
                    if next == (1 << code_size) && code_size < 12 {
                        code_size += 1;
                    }
                }
            }
            prev = Some(code);
            if out.len() >= expected {
                break;
            }
        }
        out.truncate(expected);
        out
    }

    #[test]
    fn lzw_round_trips_at_every_min_code_size() {
        let mut state = 0x1234_5678u32;
        let mut next_byte = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        for min_code in 2..=8u8 {
            let alphabet = 1u16 << min_code;
            for len in [1usize, 1_000, 60_000] {
                let indices: Vec<u8> = (0..len)
                    .map(|_| (u16::from(next_byte()) % alphabet) as u8)
                    .collect();
                let mut lzw = LzwCompressor::new();
                let compressed = lzw.compress(&indices, min_code);
                assert_eq!(
                    lzw_decode(min_code, &compressed, len),
                    indices,
                    "min_code={min_code} len={len}"
                );
                // Reusing the compressor (dictionary clear) is exact.
                let again = lzw.compress(&indices, min_code);
                assert_eq!(again, compressed);
            }
        }
    }

    #[test]
    fn lzw_compresses_flat_and_bounds_noise() {
        assert!(!lzw_compress(&[]).is_empty());
        let flat = vec![3u8; 100_000];
        assert!(lzw_compress(&flat).len() < flat.len() / 20);
        // Smaller minimum code = smaller output for few colours.
        let few: Vec<u8> = (0..50_000).map(|i| (i % 4) as u8).collect();
        let mut lzw = LzwCompressor::new();
        assert!(lzw.compress(&few, 2).len() < lzw.compress(&few, 8).len());
    }

    #[test]
    fn table_size_is_smallest_power_of_two() {
        assert_eq!(table_size(1), (2, 2));
        assert_eq!(table_size(2), (2, 2));
        assert_eq!(table_size(3), (4, 2));
        assert_eq!(table_size(64), (64, 6));
        assert_eq!(table_size(65), (128, 7));
        assert_eq!(table_size(256), (256, 8));
    }

    #[test]
    fn writes_sized_header_and_trailer() {
        let palette = [[0u8; 3], [255, 255, 255], [255, 0, 0]];
        let mut buf = Vec::new();
        let min_code = write_header(&mut buf, 2, 2, &palette).unwrap();
        assert_eq!(min_code, 2);
        // Packed byte: GCT present, 4-entry table (size bits = 1).
        assert_eq!(buf[10], 0xf1);
        let frame = GifFrame {
            indices: &[0, 1, 2, 3],
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            delay_cs: 10,
            transparent_index: Some(3),
            min_code_size: min_code,
        };
        write_frame(&mut buf, &frame, &mut LzwCompressor::new()).unwrap();
        write_trailer(&mut buf).unwrap();
        assert_eq!(&buf[0..6], b"GIF89a");
        assert_eq!(*buf.last().unwrap(), 0x3b);
    }
}
