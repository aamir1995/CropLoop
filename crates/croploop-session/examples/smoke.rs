//! End-to-end smoke test: synthetic source → spool → GIF.
//!
//! 640x360 synthetic source stepping 100 ms per frame, recorded at
//! 10 fps into a 320x180 region for ~30 frames, then encoded.
//! Verifies the GIF89a header and logical screen dimensions,
//! prints a JSON-ish summary, exits 0 on success / 1 on failure.
//! Uses temp dirs with a unique suffix and cleans up after itself.

use std::path::PathBuf;
use std::time::Duration;

use croploop_capture::{SyntheticBackend, SyntheticConfig};
use croploop_session::{RecordSession, Region, SessionConfig, SessionState};

fn main() {
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{{\"ok\": false, \"error\": \"{message}\"}}");
            1
        }
    });
}

fn run() -> Result<(), String> {
    let suffix = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let root: PathBuf = std::env::temp_dir().join(format!("croploop-session-smoke-{suffix}"));
    let result = run_in(&root);
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn run_in(root: &std::path::Path) -> Result<(), String> {
    let backend = SyntheticBackend::new(SyntheticConfig {
        source_width: 640,
        source_height: 360,
        step: Duration::from_millis(100),
        frame_limit: None,
        all_black: false,
    });
    let config = SessionConfig {
        fps: 10,
        save_dir: root.join("save"),
        spool_dir: root.join("spool"),
        ..Default::default()
    };
    let mut session = RecordSession::new(config, backend, Box::new(|_| {}));

    session
        .start(Region::new(0, 0, 320, 180))
        .map_err(|e| e.to_string())?;
    for _ in 0..30 {
        session
            .pump(Duration::from_millis(100))
            .map_err(|e| e.to_string())?;
    }
    session.stop().map_err(|e| e.to_string())?;
    if session.state() != SessionState::Encoding {
        return Err(format!(
            "expected Encoding after stop, got {:?}",
            session.state()
        ));
    }
    let result = session
        .encode(&mut |_, _| true)
        .map_err(|e| e.to_string())?;
    if session.state() != SessionState::Result {
        return Err(format!(
            "expected Result after encode, got {:?}",
            session.state()
        ));
    }
    if !result.gif_path.exists() {
        return Err("GIF file does not exist".to_string());
    }
    let bytes = std::fs::read(&result.gif_path).map_err(|e| e.to_string())?;
    if bytes.len() < 10 || &bytes[0..6] != b"GIF89a" {
        return Err("GIF89a header missing".to_string());
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]);
    let height = u16::from_le_bytes([bytes[8], bytes[9]]);
    if (width, height) != (320, 180) {
        return Err(format!("logical screen {width}x{height}, expected 320x180"));
    }

    println!(
        "{{\"ok\": true, \"gif\": \"{}\", \"width\": {}, \"height\": {}, \
         \"frames\": {}, \"duration_ms\": {}, \"size_bytes\": {}, \
         \"dropped_frames\": {}}}",
        result.gif_path.display(),
        result.width,
        result.height,
        result.frames,
        result.duration.as_millis(),
        result.size_bytes,
        result.dropped_frames,
    );
    Ok(())
}
