//! CropLoop spool: record-to-disk, encode after Stop.
//!
//! Engine crate — no Tauri dependency. Recording writes compressed
//! changed rectangles plus timestamps to a spool file in the app
//! cache folder; encoding reads it back after Stop. That decouples
//! capture from encode CPU, powers "Re-export smaller", and means a
//! crash never silently loses a take: chunks are length+CRC framed,
//! so recovery keeps everything up to the last complete chunk
//! (validated by Spike 4). M1 implements writer/reader; M0 fixes
//! the format constants and chunk header layout.

use croploop_core::Region;

pub mod paths;
pub mod qoi;
pub mod writer_reader;

pub use writer_reader::{
    crc32, create_spool_file, read_spool_bytes, read_spool_file, OverlayMetadata, SpoolContents,
    SpoolError, SpoolFrame, SpoolWriter, WriteOutcome,
};

/// File magic, first 4 bytes of every spool file.
pub const MAGIC: &[u8; 4] = b"CLSP";
/// Spool format version. Bump on any incompatible layout change;
/// readers must refuse newer versions rather than guess.
pub const FORMAT_VERSION: u16 = 1;
/// A full keyframe is written at least this often, bounding
/// re-export seek and crash-recovery loss.
pub const KEYFRAME_INTERVAL_FRAMES: u64 = 100;
/// Default spool size cap. At the cap, recording stops and saves
/// (never discards); the UI warns at 80%.
pub const DEFAULT_CAP_BYTES: u64 = 500 * 1024 * 1024;
/// Fraction of the cap at which the user is warned.
pub const CAP_WARN_FRACTION: f64 = 0.8;

/// What a chunk contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChunkKind {
    /// Full frame, QOI + compression.
    Keyframe = 1,
    /// Changed rectangle against the previous frame.
    DirtyRect = 2,
    /// Overlay metadata (cursor position, click highlight, text
    /// frame) composited at encode time, not baked into pixels.
    Overlay = 3,
    /// Clean end of recording. Absence means crash/quit; recover.
    End = 4,
}

impl ChunkKind {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(ChunkKind::Keyframe),
            2 => Some(ChunkKind::DirtyRect),
            3 => Some(ChunkKind::Overlay),
            4 => Some(ChunkKind::End),
            _ => None,
        }
    }
}

/// On-disk chunk header: kind (1) + payload length (4, LE) +
/// CRC-32 of payload (4, LE) + timestamp centiseconds (8, LE).
/// Fixed size so a torn final chunk is detectable by length alone
/// and a corrupt one by CRC.
pub const CHUNK_HEADER_LEN: usize = 1 + 4 + 4 + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHeader {
    pub kind: ChunkKind,
    pub payload_len: u32,
    pub payload_crc32: u32,
    /// Quantized timestamp (croploop-core), centiseconds from start.
    pub pts_cs: u64,
}

impl ChunkHeader {
    pub fn to_bytes(&self) -> [u8; CHUNK_HEADER_LEN] {
        let mut out = [0u8; CHUNK_HEADER_LEN];
        out[0] = self.kind as u8;
        out[1..5].copy_from_slice(&self.payload_len.to_le_bytes());
        out[5..9].copy_from_slice(&self.payload_crc32.to_le_bytes());
        out[9..17].copy_from_slice(&self.pts_cs.to_le_bytes());
        out
    }

    /// Parse a header. `None` means truncated or unknown kind —
    /// during recovery that marks the end of the readable spool.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < CHUNK_HEADER_LEN {
            return None;
        }
        Some(ChunkHeader {
            kind: ChunkKind::from_byte(bytes[0])?,
            payload_len: u32::from_le_bytes(bytes[1..5].try_into().ok()?),
            payload_crc32: u32::from_le_bytes(bytes[5..9].try_into().ok()?),
            pts_cs: u64::from_le_bytes(bytes[9..17].try_into().ok()?),
        })
    }
}

/// Spool file header: magic + version + recorded region. The region
/// is fixed for a take (resize is locked while recording).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpoolHeader {
    pub version: u16,
    pub region: Region,
}

pub const SPOOL_HEADER_LEN: usize = 4 + 2 + 4 * 4;

impl SpoolHeader {
    pub fn new(region: Region) -> Self {
        Self {
            version: FORMAT_VERSION,
            region,
        }
    }

    pub fn to_bytes(&self) -> [u8; SPOOL_HEADER_LEN] {
        let mut out = [0u8; SPOOL_HEADER_LEN];
        out[0..4].copy_from_slice(MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..10].copy_from_slice(&self.region.x.to_le_bytes());
        out[10..14].copy_from_slice(&self.region.y.to_le_bytes());
        out[14..18].copy_from_slice(&self.region.width.to_le_bytes());
        out[18..22].copy_from_slice(&self.region.height.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SPOOL_HEADER_LEN || &bytes[0..4] != MAGIC {
            return None;
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
        if version > FORMAT_VERSION {
            return None;
        }
        Some(SpoolHeader {
            version,
            region: Region::new(
                i32::from_le_bytes(bytes[6..10].try_into().ok()?),
                i32::from_le_bytes(bytes[10..14].try_into().ok()?),
                u32::from_le_bytes(bytes[14..18].try_into().ok()?),
                u32::from_le_bytes(bytes[18..22].try_into().ok()?),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_header_round_trips_and_rejects_torn_writes() {
        let header = ChunkHeader {
            kind: ChunkKind::DirtyRect,
            payload_len: 1234,
            payload_crc32: 0xdead_beef,
            pts_cs: 12_000,
        };
        let bytes = header.to_bytes();
        assert_eq!(ChunkHeader::from_bytes(&bytes), Some(header));
        // Truncated header (crash mid-write) is not readable.
        assert_eq!(ChunkHeader::from_bytes(&bytes[..10]), None);
        // Unknown kind is not readable.
        let mut bad = bytes;
        bad[0] = 99;
        assert_eq!(ChunkHeader::from_bytes(&bad), None);
    }

    #[test]
    fn spool_header_round_trips_and_checks_magic_and_version() {
        let header = SpoolHeader::new(Region::new(10, 20, 800, 450));
        let bytes = header.to_bytes();
        assert_eq!(SpoolHeader::from_bytes(&bytes), Some(header));

        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert_eq!(SpoolHeader::from_bytes(&bad_magic), None);

        let mut future = bytes;
        future[4..6].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        assert_eq!(SpoolHeader::from_bytes(&future), None);
    }
}
