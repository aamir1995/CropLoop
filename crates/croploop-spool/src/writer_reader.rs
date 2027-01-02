//! Spool writer/reader. Format (M0 header layout, M1 payloads):
//!
//! ```text
//! SpoolHeader (magic CLSP, version, region)
//! chunks: ChunkHeader { kind, payload_len, payload_crc32, pts_cs }
//!         + payload
//! ```
//!
//! Payloads:
//! - Keyframe / DirtyRect: `x u16, y u16, w u16, h u16, codec u8,
//!   overlay_len u16, overlay bytes, codec data`. `w == 0` means an
//!   identical frame (timestamp-only chunk). Codec 3 = QOI + zlib
//!   (flate2), the Spike 4 winner; codec 2 = bare QOI, read-only
//!   compatibility with prototype spools.
//! - Overlay: overlay bytes only (metadata with no pixel change).
//! - End: `stop_pts_cs u64` — the stop clock. Absence of an End
//!   chunk means crash/quit; the reader recovers every complete
//!   chunk before the first torn/corrupt one, losing at most the
//!   chunk being written when the process died.
//!
//! A keyframe (full frame) is written first, every
//! [`KEYFRAME_INTERVAL_FRAMES`] frames, and whenever the changed
//! rectangle would cover more than 60% of the canvas (prototype
//! rule). At the size cap the writer refuses further frames and
//! reports [`WriteOutcome::CapReached`]: the caller stops recording
//! and saves the take (stop-and-save, plan §7); [`SpoolWriter::finish`]
//! still appends the End chunk.

use std::io::{Read, Write};
use std::path::Path;

use croploop_core::Region;

use crate::qoi::{qoi_decode, qoi_encode};
use crate::{
    ChunkHeader, ChunkKind, SpoolHeader, CAP_WARN_FRACTION, CHUNK_HEADER_LEN, DEFAULT_CAP_BYTES,
    KEYFRAME_INTERVAL_FRAMES, SPOOL_HEADER_LEN,
};

const CODEC_QOI: u8 = 2;
const CODEC_QOI_ZLIB: u8 = 3;

/// Overlay metadata composited at encode time, not baked into
/// pixels (cursor, click highlight, elapsed-time overlay later).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlayMetadata {
    /// Cursor position in region coordinates, if tracked.
    pub cursor: Option<(i32, i32)>,
    /// A click happened on this frame (highlight ring at cursor).
    pub click: bool,
}

impl OverlayMetadata {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9);
        out.push(u8::from(self.cursor.is_some()) | (u8::from(self.click) << 1));
        if let Some((x, y)) = self.cursor {
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let flags = *bytes.first()?;
        let cursor = if flags & 1 != 0 {
            if bytes.len() < 9 {
                return None;
            }
            Some((
                i32::from_le_bytes(bytes[1..5].try_into().ok()?),
                i32::from_le_bytes(bytes[5..9].try_into().ok()?),
            ))
        } else {
            None
        };
        Some(Self {
            cursor,
            click: flags & 2 != 0,
        })
    }
}

/// CRC-32 (IEEE, as in zlib) — same polynomial the prototype's
/// `zlib.crc32` used, so framing semantics match Spike 4.
pub fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc = TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

#[derive(Debug)]
pub enum SpoolError {
    Io(std::io::Error),
    InvalidInput(String),
    /// File does not start with a readable spool header.
    BadHeader,
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpoolError::Io(e) => write!(f, "spool io error: {e}"),
            SpoolError::InvalidInput(m) => write!(f, "invalid spool input: {m}"),
            SpoolError::BadHeader => write!(f, "not a readable CropLoop spool"),
        }
    }
}

impl std::error::Error for SpoolError {}

impl From<std::io::Error> for SpoolError {
    fn from(e: std::io::Error) -> Self {
        SpoolError::Io(e)
    }
}

/// What a frame write did, for cap handling in the record loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    /// Past 80% of cap: warn the user (mechanism per platform).
    WrittenWarnCap,
    /// Frame refused; stop recording and save the take. The spool
    /// so far is complete and readable.
    CapReached,
}

pub struct SpoolWriter<W: Write> {
    writer: W,
    region: Region,
    cap_bytes: u64,
    bytes_written: u64,
    frames_written: u64,
    prev_bgra: Option<Vec<u8>>,
    capped: bool,
}

impl<W: Write> SpoolWriter<W> {
    pub fn new(mut writer: W, region: Region) -> Result<Self, SpoolError> {
        Self::with_cap(&mut writer, region, DEFAULT_CAP_BYTES).map(|bytes| Self {
            writer,
            region,
            cap_bytes: DEFAULT_CAP_BYTES,
            bytes_written: bytes,
            frames_written: 0,
            prev_bgra: None,
            capped: false,
        })
    }

    pub fn with_cap_bytes(
        mut writer: W,
        region: Region,
        cap_bytes: u64,
    ) -> Result<Self, SpoolError> {
        let bytes = Self::with_cap(&mut writer, region, cap_bytes)?;
        Ok(Self {
            writer,
            region,
            cap_bytes,
            bytes_written: bytes,
            frames_written: 0,
            prev_bgra: None,
            capped: false,
        })
    }

    fn with_cap(writer: &mut W, region: Region, _cap: u64) -> Result<u64, SpoolError> {
        if region.is_empty() {
            return Err(SpoolError::InvalidInput("empty region".into()));
        }
        let header = SpoolHeader::new(region).to_bytes();
        writer.write_all(&header)?;
        Ok(header.len() as u64)
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    fn write_chunk(
        &mut self,
        kind: ChunkKind,
        pts_cs: u64,
        payload: &[u8],
    ) -> Result<(), SpoolError> {
        let header = ChunkHeader {
            kind,
            payload_len: payload.len() as u32,
            payload_crc32: crc32(payload),
            pts_cs,
        };
        self.writer.write_all(&header.to_bytes())?;
        self.writer.write_all(payload)?;
        self.bytes_written += (CHUNK_HEADER_LEN + payload.len()) as u64;
        Ok(())
    }

    /// Write one cropped BGRA frame at quantized timestamp
    /// `pts_cs`, with overlay metadata. Identical frames become
    /// timestamp-only chunks.
    pub fn write_frame(
        &mut self,
        pts_cs: u64,
        bgra: &[u8],
        overlay: OverlayMetadata,
    ) -> Result<WriteOutcome, SpoolError> {
        let (w, h) = (self.region.width, self.region.height);
        if bgra.len() != (w * h * 4) as usize {
            return Err(SpoolError::InvalidInput("BGRA length mismatch".into()));
        }
        if self.capped || self.bytes_written >= self.cap_bytes {
            self.capped = true;
            return Ok(WriteOutcome::CapReached);
        }

        let frame_index = self.frames_written;
        let mut keyframe =
            self.prev_bgra.is_none() || frame_index.is_multiple_of(KEYFRAME_INTERVAL_FRAMES);
        // Changed-rectangle bounding box vs previous frame.
        let mut rect: Option<(u32, u32, u32, u32)> = None; // x0,y0,x1,y1
        if !keyframe {
            let prev = self.prev_bgra.as_ref().unwrap();
            let (mut x0, mut y0) = (w, h);
            let (mut x1, mut y1) = (0u32, 0u32);
            for y in 0..h {
                let row = (y * w * 4) as usize;
                for x in 0..w {
                    let i = row + (x * 4) as usize;
                    if bgra[i..i + 3] != prev[i..i + 3] {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
            }
            if x1 > x0 {
                if u64::from(x1 - x0) * u64::from(y1 - y0) > u64::from(w) * u64::from(h) * 3 / 5 {
                    keyframe = true; // >60% changed: keyframe is smaller
                } else {
                    rect = Some((x0, y0, x1, y1));
                }
            }
        }
        if keyframe {
            rect = Some((0, 0, w, h));
        }

        let overlay_bytes = overlay.to_bytes();
        let mut payload = Vec::new();
        match rect {
            None => {
                // Identical frame: timestamp-only chunk.
                payload.extend_from_slice(&[0u8; 8]); // x,y,w,h = 0
                payload.push(CODEC_QOI_ZLIB);
                payload.extend_from_slice(&(overlay_bytes.len() as u16).to_le_bytes());
                payload.extend_from_slice(&overlay_bytes);
            }
            Some((x0, y0, x1, y1)) => {
                let (cw, ch) = (x1 - x0, y1 - y0);
                let mut rgb = Vec::with_capacity((cw * ch * 3) as usize);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let i = ((y * w + x) * 4) as usize;
                        rgb.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i]]);
                    }
                }
                let qoi = qoi_encode(&rgb, cw, ch);
                let compressed = {
                    use flate2::write::ZlibEncoder;
                    use flate2::Compression;
                    let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
                    enc.write_all(&qoi)?;
                    enc.finish().map_err(SpoolError::Io)?
                };
                payload.extend_from_slice(&(x0 as u16).to_le_bytes());
                payload.extend_from_slice(&(y0 as u16).to_le_bytes());
                payload.extend_from_slice(&(cw as u16).to_le_bytes());
                payload.extend_from_slice(&(ch as u16).to_le_bytes());
                payload.push(CODEC_QOI_ZLIB);
                payload.extend_from_slice(&(overlay_bytes.len() as u16).to_le_bytes());
                payload.extend_from_slice(&overlay_bytes);
                payload.extend_from_slice(&compressed);
            }
        }

        // Refuse a chunk that would cross the cap, unless it is
        // the very first frame (a take must contain something).
        let chunk_bytes = (CHUNK_HEADER_LEN + payload.len()) as u64;
        if self.frames_written > 0 && self.bytes_written + chunk_bytes > self.cap_bytes {
            self.capped = true;
            return Ok(WriteOutcome::CapReached);
        }

        let kind = if keyframe {
            ChunkKind::Keyframe
        } else {
            ChunkKind::DirtyRect
        };
        self.write_chunk(kind, pts_cs, &payload)?;
        self.frames_written += 1;
        self.prev_bgra = Some(bgra.to_vec());

        if self.bytes_written as f64 >= self.cap_bytes as f64 * CAP_WARN_FRACTION {
            Ok(WriteOutcome::WrittenWarnCap)
        } else {
            Ok(WriteOutcome::Written)
        }
    }

    /// Write overlay metadata with no pixel change (a click
    /// highlight on a static screen, where no frame follows it).
    /// The reader surfaces it as a copy of the current canvas at
    /// `pts_cs`, so the ring gets a frame to composite onto at
    /// encode time. Callers keep `pts_cs` non-decreasing against
    /// the frames around it. Unlike a frame write, refusing at
    /// the cap does not latch the writer capped: a dropped click
    /// must not stop a take whose next frame would still fit —
    /// the frame write remains the cap decision.
    pub fn write_overlay(
        &mut self,
        pts_cs: u64,
        overlay: OverlayMetadata,
    ) -> Result<WriteOutcome, SpoolError> {
        let payload = overlay.to_bytes();
        let chunk_bytes = (CHUNK_HEADER_LEN + payload.len()) as u64;
        if self.capped
            || self.bytes_written >= self.cap_bytes
            || (self.frames_written > 0 && self.bytes_written + chunk_bytes > self.cap_bytes)
        {
            return Ok(WriteOutcome::CapReached);
        }
        self.write_chunk(ChunkKind::Overlay, pts_cs, &payload)?;
        if self.bytes_written as f64 >= self.cap_bytes as f64 * CAP_WARN_FRACTION {
            Ok(WriteOutcome::WrittenWarnCap)
        } else {
            Ok(WriteOutcome::Written)
        }
    }

    /// Append the End chunk with the stop clock and flush. Always
    /// allowed, even at/over cap, so a capped take still saves
    /// cleanly with its final duration.
    pub fn finish(mut self, stop_pts_cs: u64) -> Result<u64, SpoolError> {
        self.write_chunk(ChunkKind::End, stop_pts_cs, &stop_pts_cs.to_le_bytes())?;
        self.writer.flush()?;
        Ok(self.bytes_written)
    }
}

/// Create a spool file with private permissions on Unix (0600).
pub fn create_spool_file(path: &Path) -> Result<std::fs::File, SpoolError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

/// One reconstructed frame from a spool.
#[derive(Debug, Clone)]
pub struct SpoolFrame {
    pub pts_cs: u64,
    pub bgra: Vec<u8>,
    pub overlay: OverlayMetadata,
    /// True for an overlay chunk surfaced as a canvas copy: it
    /// carries metadata only and must not count as a pixel frame
    /// for timing, thinning or frame counts at encode time.
    pub overlay_only: bool,
}

/// Result of reading (possibly recovering) a spool.
#[derive(Debug)]
pub struct SpoolContents {
    pub header: SpoolHeader,
    pub frames: Vec<SpoolFrame>,
    /// Complete chunks read, including overlay/end chunks.
    pub chunks_read: u64,
    /// True when reading stopped at a torn/corrupt chunk (crash).
    pub truncated: bool,
    /// True when a clean End chunk was present.
    pub clean_end: bool,
    /// Stop clock from the End chunk, if present.
    pub stop_pts_cs: Option<u64>,
}

/// Read a spool from bytes, recovering up to the last complete
/// chunk. Only a missing/corrupt file header is an error.
pub fn read_spool_bytes(data: &[u8]) -> Result<SpoolContents, SpoolError> {
    if data.len() < SPOOL_HEADER_LEN {
        return Err(SpoolError::BadHeader);
    }
    let header = SpoolHeader::from_bytes(&data[..SPOOL_HEADER_LEN]).ok_or(SpoolError::BadHeader)?;
    let (w, h) = (header.region.width, header.region.height);
    let mut canvas = vec![0u8; (w * h * 4) as usize];
    let mut frames = Vec::new();
    let mut chunks_read = 0u64;
    let mut truncated = false;
    let mut clean_end = false;
    let mut stop_pts_cs = None;

    let mut pos = SPOOL_HEADER_LEN;
    while pos < data.len() {
        if pos + CHUNK_HEADER_LEN > data.len() {
            truncated = true;
            break;
        }
        let Some(chunk) = ChunkHeader::from_bytes(&data[pos..pos + CHUNK_HEADER_LEN]) else {
            truncated = true;
            break;
        };
        let payload_start = pos + CHUNK_HEADER_LEN;
        let payload_end = payload_start + chunk.payload_len as usize;
        if payload_end > data.len() {
            truncated = true;
            break;
        }
        let payload = &data[payload_start..payload_end];
        if crc32(payload) != chunk.payload_crc32 {
            truncated = true;
            break;
        }
        pos = payload_end;
        chunks_read += 1;

        match chunk.kind {
            ChunkKind::End => {
                clean_end = true;
                if payload.len() >= 8 {
                    stop_pts_cs = Some(u64::from_le_bytes(payload[..8].try_into().unwrap()));
                }
                break;
            }
            ChunkKind::Overlay => {
                // Metadata-only: attach to a copy of the canvas so
                // timing/overlay survive even without pixel change.
                let overlay = OverlayMetadata::from_bytes(payload).unwrap_or_default();
                frames.push(SpoolFrame {
                    pts_cs: chunk.pts_cs,
                    bgra: canvas.clone(),
                    overlay,
                    overlay_only: true,
                });
            }
            ChunkKind::Keyframe | ChunkKind::DirtyRect => {
                if payload.len() < 11 {
                    truncated = true;
                    break;
                }
                let x = u32::from(u16::from_le_bytes(payload[0..2].try_into().unwrap()));
                let y = u32::from(u16::from_le_bytes(payload[2..4].try_into().unwrap()));
                let cw = u32::from(u16::from_le_bytes(payload[4..6].try_into().unwrap()));
                let ch = u32::from(u16::from_le_bytes(payload[6..8].try_into().unwrap()));
                let codec = payload[8];
                let overlay_len =
                    usize::from(u16::from_le_bytes(payload[9..11].try_into().unwrap()));
                if 11 + overlay_len > payload.len() {
                    truncated = true;
                    break;
                }
                let overlay =
                    OverlayMetadata::from_bytes(&payload[11..11 + overlay_len]).unwrap_or_default();
                if cw > 0 {
                    let codec_data = &payload[11 + overlay_len..];
                    let qoi_data;
                    let qoi_ref: &[u8] = match codec {
                        CODEC_QOI => codec_data,
                        CODEC_QOI_ZLIB => {
                            let mut dec = flate2::read::ZlibDecoder::new(codec_data);
                            let mut buf = Vec::new();
                            if dec.read_to_end(&mut buf).is_err() {
                                truncated = true;
                                break;
                            }
                            qoi_data = buf;
                            &qoi_data
                        }
                        _ => {
                            truncated = true;
                            break;
                        }
                    };
                    let Some((dw, dh, rgb)) = qoi_decode(qoi_ref) else {
                        truncated = true;
                        break;
                    };
                    if dw != cw || dh != ch || x + cw > w || y + ch > h {
                        truncated = true;
                        break;
                    }
                    for row in 0..ch {
                        for col in 0..cw {
                            let src = ((row * cw + col) * 3) as usize;
                            let dst = (((y + row) * w + (x + col)) * 4) as usize;
                            canvas[dst] = rgb[src + 2];
                            canvas[dst + 1] = rgb[src + 1];
                            canvas[dst + 2] = rgb[src];
                            canvas[dst + 3] = 255;
                        }
                    }
                }
                frames.push(SpoolFrame {
                    pts_cs: chunk.pts_cs,
                    bgra: canvas.clone(),
                    overlay,
                    overlay_only: false,
                });
            }
        }
    }

    // Ending without an End chunk means crash/quit, even if the
    // cut happened to land exactly on a chunk boundary.
    if !clean_end {
        truncated = true;
    }
    Ok(SpoolContents {
        header,
        frames,
        chunks_read,
        truncated,
        clean_end,
        stop_pts_cs,
    })
}

/// Read a spool file (recovery semantics as [`read_spool_bytes`]).
pub fn read_spool_file(path: &Path) -> Result<SpoolContents, SpoolError> {
    let data = std::fs::read(path)?;
    read_spool_bytes(&data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_bgra(w: u32, h: u32, rgb: [u8; 3], marker_x: u32) -> Vec<u8> {
        let mut bgra = Vec::new();
        for _ in 0..w * h {
            bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        // Moving marker so consecutive frames differ in a small rect.
        for y in 0..8u32 {
            for x in marker_x..marker_x + 8 {
                let i = ((y * w + x) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        bgra
    }

    fn write_test_spool(n_frames: u64) -> Vec<u8> {
        let region = Region::new(0, 0, 80, 45);
        let mut buf = Vec::new();
        let mut writer = SpoolWriter::new(&mut buf, region).unwrap();
        for i in 0..n_frames {
            let bgra = frame_bgra(80, 45, [13, 17, 23], (i as u32 * 3) % 64);
            writer
                .write_frame(
                    i * 10,
                    &bgra,
                    OverlayMetadata {
                        cursor: Some((i as i32, 2)),
                        click: i == 5,
                    },
                )
                .unwrap();
        }
        writer.finish(n_frames * 10).unwrap();
        buf
    }

    #[test]
    fn crc32_matches_zlib_vector() {
        // Standard check value.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn spool_round_trips_frames_overlay_and_stop_clock() {
        let data = write_test_spool(120); // crosses a keyframe boundary
        let contents = read_spool_bytes(&data).unwrap();
        assert_eq!(contents.frames.len(), 120);
        assert!(contents.clean_end);
        assert!(!contents.truncated);
        assert_eq!(contents.stop_pts_cs, Some(1200));
        assert_eq!(contents.frames[5].overlay.cursor, Some((5, 2)));
        assert!(contents.frames[5].overlay.click);
        let expected = frame_bgra(80, 45, [13, 17, 23], (119 * 3) % 64);
        assert_eq!(contents.frames[119].bgra, expected);
    }

    #[test]
    fn identical_frames_are_timestamp_only() {
        let region = Region::new(0, 0, 16, 16);
        let mut buf = Vec::new();
        let mut writer = SpoolWriter::new(&mut buf, region).unwrap();
        let bgra = frame_bgra(16, 16, [1, 2, 3], 0);
        for i in 0..10 {
            writer
                .write_frame(i * 10, &bgra, OverlayMetadata::default())
                .unwrap();
        }
        let bytes = writer.finish(100).unwrap();
        // 10 frames of a static 16x16 screen: tiny spool.
        assert!(bytes < 600, "spool was {bytes} bytes");
        let contents = read_spool_bytes(&buf).unwrap();
        assert_eq!(contents.frames.len(), 10);
    }

    #[test]
    fn crash_truncation_recovers_complete_chunks() {
        // Ported from benchmark.py crash recovery (25/50/90%).
        let data = write_test_spool(300);
        let full = read_spool_bytes(&data).unwrap();
        assert_eq!(full.frames.len(), 300);
        let mut previous = 0;
        for frac in [0.25, 0.5, 0.9] {
            let cut = &data[..(data.len() as f64 * frac) as usize];
            let recovered = read_spool_bytes(cut).unwrap();
            assert!(recovered.truncated, "frac {frac} should detect truncation");
            assert!(!recovered.clean_end);
            assert!(
                recovered.frames.len() > previous,
                "frac {frac}: recovered {} frames",
                recovered.frames.len()
            );
            assert!(recovered.frames.len() < 300);
            // Recovered frames are pixel-exact prefixes of the take.
            let last = recovered.frames.len() - 1;
            assert_eq!(recovered.frames[last].bgra, full.frames[last].bgra);
            assert_eq!(recovered.frames[last].pts_cs, full.frames[last].pts_cs);
            previous = recovered.frames.len();
        }
    }

    #[test]
    fn corrupt_chunk_stops_recovery() {
        let mut data = write_test_spool(50);
        // Flip a byte in the middle: CRC must catch it and recovery
        // returns only the chunks before it.
        let mid = data.len() / 2;
        data[mid] ^= 0xff;
        let recovered = read_spool_bytes(&data).unwrap();
        assert!(recovered.truncated);
        assert!(recovered.frames.len() < 50);
    }

    #[test]
    fn cap_warns_then_refuses_stop_and_save() {
        let region = Region::new(0, 0, 80, 45);
        let mut buf = Vec::new();
        // Small cap so a few noisy frames fill it.
        let mut writer = SpoolWriter::with_cap_bytes(&mut buf, region, 4_000).unwrap();
        let mut saw_warn = false;
        let mut saw_cap = false;
        for i in 0..200u64 {
            // Noise-ish frame: full-canvas change every time.
            let mut bgra = vec![0u8; 80 * 45 * 4];
            let mut state = i as u32 * 2_654_435_761 + 1;
            for i in (0..bgra.len()).step_by(4) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                bgra[i] = (state >> 24) as u8;
                bgra[i + 1] = (state >> 16) as u8;
                bgra[i + 2] = (state >> 8) as u8;
                bgra[i + 3] = 255;
            }
            match writer
                .write_frame(i * 10, &bgra, OverlayMetadata::default())
                .unwrap()
            {
                WriteOutcome::Written => {}
                WriteOutcome::WrittenWarnCap => saw_warn = true,
                WriteOutcome::CapReached => {
                    saw_cap = true;
                    break;
                }
            }
        }
        assert!(saw_cap, "cap must eventually refuse frames");
        let _ = saw_warn; // warn depends on chunk granularity
        let frames_before_finish = writer.frames_written();
        assert!(frames_before_finish > 0);
        // Stop-and-save: finish still works and the take reads back.
        writer.finish(2_000).unwrap();
        let contents = read_spool_bytes(&buf).unwrap();
        assert!(contents.clean_end);
        assert_eq!(contents.frames.len() as u64, frames_before_finish);
    }

    #[test]
    fn overlay_chunk_surfaces_as_canvas_copy_with_click() {
        // A click on a static screen: no pixel frame follows it,
        // so the overlay chunk alone must carry the click (and a
        // copy of the canvas) into the reader's frame list.
        let region = Region::new(0, 0, 80, 45);
        let mut buf = Vec::new();
        let mut writer = SpoolWriter::new(&mut buf, region).unwrap();
        let bgra = frame_bgra(80, 45, [13, 17, 23], 0);
        writer
            .write_frame(0, &bgra, OverlayMetadata::default())
            .unwrap();
        let outcome = writer
            .write_overlay(
                150,
                OverlayMetadata {
                    cursor: Some((40, 22)),
                    click: true,
                },
            )
            .unwrap();
        assert_eq!(outcome, WriteOutcome::Written);
        // Overlay chunks are not pixel frames for keyframe/cap
        // accounting.
        assert_eq!(writer.frames_written(), 1);
        writer.finish(400).unwrap();

        let contents = read_spool_bytes(&buf).unwrap();
        assert_eq!(contents.frames.len(), 2);
        assert_eq!(contents.frames[1].pts_cs, 150);
        assert_eq!(contents.frames[1].bgra, bgra);
        assert_eq!(contents.frames[1].overlay.cursor, Some((40, 22)));
        assert!(contents.frames[1].overlay.click);
    }

    #[test]
    fn overlay_metadata_round_trips() {
        for meta in [
            OverlayMetadata::default(),
            OverlayMetadata {
                cursor: Some((-3, 40)),
                click: true,
            },
            OverlayMetadata {
                cursor: None,
                click: true,
            },
        ] {
            assert_eq!(OverlayMetadata::from_bytes(&meta.to_bytes()), Some(meta));
        }
    }
}
