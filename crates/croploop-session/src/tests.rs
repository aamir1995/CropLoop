use super::*;
use croploop_capture::{SyntheticBackend, SyntheticConfig};
use std::sync::{Arc, Mutex};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("croploop-session-test-{label}-{}", unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type EventLog = Arc<Mutex<Vec<SessionEvent>>>;

fn synthetic(step_ms: u64, frame_limit: Option<u64>) -> SyntheticBackend {
    SyntheticBackend::new(SyntheticConfig {
        source_width: 640,
        source_height: 360,
        step: Duration::from_millis(step_ms),
        frame_limit,
        all_black: false,
    })
}

fn session(
    dir: &TempDir,
    backend: SyntheticBackend,
    tweak: impl FnOnce(&mut SessionConfig),
) -> (RecordSession<SyntheticBackend>, EventLog) {
    let mut config = SessionConfig {
        save_dir: dir.path().join("save"),
        spool_dir: dir.path().join("spool"),
        ..Default::default()
    };
    tweak(&mut config);
    let log: EventLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let session = RecordSession::new(
        config,
        backend,
        Box::new(move |event| sink.lock().unwrap().push(event)),
    );
    (session, log)
}

fn pump_n(session: &mut RecordSession<SyntheticBackend>, n: usize) {
    for _ in 0..n {
        session.pump(Duration::from_millis(50)).unwrap();
    }
}

fn gif_dims(path: &Path) -> (u16, u16) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[0..6], b"GIF89a", "GIF header");
    (
        u16::from_le_bytes([bytes[6], bytes[7]]),
        u16::from_le_bytes([bytes[8], bytes[9]]),
    )
}

fn has_event(log: &EventLog, pred: impl Fn(&SessionEvent) -> bool) -> bool {
    log.lock().unwrap().iter().any(pred)
}

#[test]
fn e2e_synthetic_to_spool_to_gif() {
    let dir = TempDir::new("e2e");
    let (mut s, log) = session(&dir, synthetic(100, None), |_| {});
    assert_eq!(s.state(), SessionState::Idle);
    s.start(Region::new(0, 0, 320, 180)).unwrap();
    assert_eq!(s.state(), SessionState::Recording);
    assert!(s.spool_path().unwrap().exists());
    pump_n(&mut s, 30);
    s.stop().unwrap();
    assert_eq!(s.state(), SessionState::Encoding);

    let mut progress_calls = 0;
    let result = s
        .encode(&mut |done, total| {
            progress_calls += 1;
            assert!(done >= 1 && done <= total);
            true
        })
        .unwrap();
    assert_eq!(s.state(), SessionState::Result);
    assert!(progress_calls > 0);
    assert_eq!(gif_dims(&result.gif_path), (320, 180));
    assert_eq!((result.width, result.height), (320, 180));
    assert_eq!(result.frames, 30);
    assert_eq!(result.dropped_frames, 0);
    assert_eq!(s.dropped_frames(), 0);
    assert_eq!(result.quality, Quality::Balanced);
    assert!(result.size_bytes > 0);
    assert_eq!(
        result.size_bytes,
        std::fs::metadata(&result.gif_path).unwrap().len()
    );
    // 30 frames at 10 fps, stop clock at last frame: ~2.9 s.
    let secs = result.duration.as_secs_f64();
    assert!((2.8..=3.0).contains(&secs), "duration {secs}");
    assert!(result.spool_path.exists());
    assert_eq!(s.result().unwrap().gif_path, result.gif_path);
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::EncodeFinished(_)
    )));
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::EncodeProgress { .. }
    )));
}

#[test]
fn pause_resume_excludes_paused_time() {
    let dir = TempDir::new("pause");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 10); // pts 0..900 ms
    s.pause().unwrap();
    assert_eq!(s.state(), SessionState::Paused);
    pump_n(&mut s, 10); // pts 1000..1900 ms, discarded
    s.resume().unwrap();
    assert_eq!(s.state(), SessionState::Recording);
    pump_n(&mut s, 10); // pts 2000..2900 ms
    s.stop().unwrap();
    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(result.frames, 20);
    // 20 recorded frames at 10 fps ≈ 1.9 s, not 2.9 s.
    let secs = result.duration.as_secs_f64();
    assert!((1.8..=2.05).contains(&secs), "duration {secs}");
}

#[test]
fn cancel_encode_keeps_spool_and_retry_succeeds() {
    let dir = TempDir::new("cancel-encode");
    let (mut s, log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 15);
    s.stop().unwrap();
    let spool = s.spool_path().unwrap().to_path_buf();

    let err = s.encode(&mut |_, _| false).unwrap_err();
    assert!(matches!(err, SessionError::Cancelled));
    assert_eq!(s.state(), SessionState::Encoding);
    assert!(spool.exists(), "spool kept after cancel");
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::EncodeCancelled
    )));
    // No partial GIF left in the save folder.
    let save_dir = dir.path().join("save");
    let leftovers: Vec<_> = std::fs::read_dir(&save_dir).unwrap().collect();
    assert!(leftovers.is_empty(), "partial gif left behind");

    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(s.state(), SessionState::Result);
    assert!(result.gif_path.exists());
}

#[test]
fn reexport_smaller_writes_copy_and_keeps_original() {
    let dir = TempDir::new("reexport");
    let (mut s, _log) = session(&dir, synthetic(100, None), |c| {
        c.quality = Quality::Sharp;
    });
    s.start(Region::new(0, 0, 320, 180)).unwrap();
    pump_n(&mut s, 30);
    s.stop().unwrap();
    let original = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(original.quality, Quality::Sharp);
    let original_bytes = std::fs::read(&original.gif_path).unwrap();

    // Gentle: a copy beside the original, same dimensions,
    // strictly smaller, labelled Small; the original is kept
    // byte-for-byte.
    let gentle = s
        .reexport_smaller(MakeSmallerMode::Gentle, &mut |_, _| true)
        .unwrap();
    assert_ne!(gentle.gif_path, original.gif_path);
    assert!(
        gentle
            .gif_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("-smaller"),
        "copy name: {:?}",
        gentle.gif_path
    );
    assert!(gentle.size_bytes < original.size_bytes);
    assert_eq!((gentle.width, gentle.height), (320, 180));
    assert_eq!(gif_dims(&gentle.gif_path), (320, 180));
    assert_eq!(gentle.quality, Quality::Small);
    assert_eq!(gentle.spool_path, original.spool_path);
    assert_eq!(gentle.region, original.region);
    assert_eq!(std::fs::read(&original.gif_path).unwrap(), original_bytes);
    assert_eq!(s.state(), SessionState::Result);
    assert_eq!(s.result().unwrap().gif_path, gentle.gif_path);

    // Gentle again from the gentle copy re-encodes with
    // identical settings, so the copy would not be smaller:
    // it is removed and the current result returns unchanged.
    let again = s
        .reexport_smaller(MakeSmallerMode::Gentle, &mut |_, _| true)
        .unwrap();
    assert_eq!(again.gif_path, gentle.gif_path);
    assert_eq!(again.size_bytes, gentle.size_bytes);
    assert_eq!(again.quality, gentle.quality);
    let stray = gentle.gif_path.with_file_name(format!(
        "{}-smaller.gif",
        gentle.gif_path.file_stem().unwrap().to_string_lossy()
    ));
    assert!(!stray.exists(), "non-smaller copy left behind: {stray:?}");
    assert_eq!(std::fs::read(&original.gif_path).unwrap(), original_bytes);

    // HalfDimensions: half the recorded dimensions, labelled
    // Small, `-half` copy beside the gentle copy, both earlier
    // files kept.
    let half = s
        .reexport_smaller(MakeSmallerMode::HalfDimensions, &mut |_, _| true)
        .unwrap();
    assert!(
        half.gif_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("-half"),
        "copy name: {:?}",
        half.gif_path
    );
    assert!(half.size_bytes < gentle.size_bytes);
    assert_eq!((half.width, half.height), (160, 90));
    assert_eq!(gif_dims(&half.gif_path), (160, 90));
    assert_eq!(half.quality, Quality::Small);
    assert_eq!(half.region, original.region);
    assert!(gentle.gif_path.exists());
    assert_eq!(std::fs::read(&original.gif_path).unwrap(), original_bytes);
    assert_eq!(s.state(), SessionState::Result);
}

#[test]
fn reexport_smaller_copy_name_is_collision_safe() {
    let dir = TempDir::new("reexport-collision");
    let (mut s, _log) = session(&dir, synthetic(100, None), |c| {
        c.quality = Quality::Sharp;
    });
    s.start(Region::new(0, 0, 320, 180)).unwrap();
    pump_n(&mut s, 30);
    s.stop().unwrap();
    let original = s.encode(&mut |_, _| true).unwrap();
    // An unrelated file already owns the natural copy name.
    let taken = original.gif_path.with_file_name(format!(
        "{}-smaller.gif",
        original.gif_path.file_stem().unwrap().to_string_lossy()
    ));
    std::fs::write(&taken, b"not a gif").unwrap();

    let copy = s
        .reexport_smaller(MakeSmallerMode::Gentle, &mut |_, _| true)
        .unwrap();
    assert_ne!(copy.gif_path, taken);
    assert!(
        copy.gif_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("-smaller-1"),
        "copy name: {:?}",
        copy.gif_path
    );
    assert!(copy.size_bytes < original.size_bytes);
    // The pre-existing file and the original are untouched.
    assert_eq!(std::fs::read(&taken).unwrap(), b"not a gif");
    assert_eq!(
        std::fs::metadata(&original.gif_path).unwrap().len(),
        original.size_bytes
    );
}

#[test]
fn reexport_smaller_cancel_keeps_current_result() {
    let dir = TempDir::new("reexport-cancel");
    let (mut s, log) = session(&dir, synthetic(100, None), |c| {
        c.quality = Quality::Sharp;
    });
    s.start(Region::new(0, 0, 320, 180)).unwrap();
    pump_n(&mut s, 30);
    s.stop().unwrap();
    let original = s.encode(&mut |_, _| true).unwrap();

    let err = s
        .reexport_smaller(MakeSmallerMode::Gentle, &mut |_, _| false)
        .unwrap_err();
    assert!(matches!(err, SessionError::Cancelled));
    assert_eq!(s.state(), SessionState::Result);
    assert_eq!(s.result().unwrap().gif_path, original.gif_path);
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::EncodeCancelled
    )));
    // No copy or placeholder left beside the original.
    let save_dir = original.gif_path.parent().unwrap();
    let names: Vec<String> = std::fs::read_dir(save_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "files beside original: {names:?}");
}

#[test]
fn safety_stop_at_max_duration() {
    let dir = TempDir::new("safety");
    let (mut s, log) = session(&dir, synthetic(100, None), |c| {
        c.max_duration = Duration::from_millis(500);
    });
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    for _ in 0..100 {
        if s.state() != SessionState::Recording {
            break;
        }
        s.pump(Duration::from_millis(50)).unwrap();
    }
    assert_eq!(s.state(), SessionState::Encoding);
    assert!(has_event(&log, |e| matches!(e, SessionEvent::SafetyStop)));
    let result = s.encode(&mut |_, _| true).unwrap();
    assert!(result.duration <= Duration::from_millis(650));
    assert!(result.frames >= 5);
}

#[test]
fn spool_cap_warns_once_and_stops_and_saves() {
    let dir = TempDir::new("cap");
    let (mut s, log) = session(&dir, synthetic(100, None), |c| {
        c.spool_cap_bytes = 64; // first frame alone crosses warn + cap
    });
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    for _ in 0..50 {
        if s.state() != SessionState::Recording {
            break;
        }
        s.pump(Duration::from_millis(50)).unwrap();
    }
    assert_eq!(s.state(), SessionState::Encoding);
    let warnings = log
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, SessionEvent::CapWarning { .. }))
        .count();
    assert_eq!(warnings, 1, "cap warning emitted once");
    assert!(has_event(&log, |e| matches!(e, SessionEvent::CapStop)));
    // Stop-and-save: the take so far still encodes.
    let result = s.encode(&mut |_, _| true).unwrap();
    assert!(result.frames >= 1);
    assert!(result.gif_path.exists());
}

#[test]
fn tiny_queue_counts_dropped_frames() {
    let dir = TempDir::new("queue-drop");
    let (mut s, _log) = session(&dir, synthetic(100, None), |c| {
        c.queue_cap_bytes = 1; // no frame fits
    });
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 5);
    assert_eq!(s.dropped_frames(), 5);
    let spool = s.spool_path().unwrap().to_path_buf();
    s.cancel_discard().unwrap();
    assert_eq!(s.state(), SessionState::Idle);
    assert!(!spool.exists(), "cancel deletes spool");
    assert!(s.spool_path().is_none());
}

#[test]
fn discard_take_deletes_gif_and_spool() {
    let dir = TempDir::new("discard");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 10);
    s.stop().unwrap();
    let result = s.encode(&mut |_, _| true).unwrap();
    assert!(result.gif_path.exists() && result.spool_path.exists());
    s.discard_take().unwrap();
    assert_eq!(s.state(), SessionState::Idle);
    assert!(!result.gif_path.exists());
    assert!(!result.spool_path.exists());
    assert!(s.result().is_none());
}

#[test]
fn source_lost_finalizes_and_saves() {
    let dir = TempDir::new("source-lost");
    let (mut s, log) = session(&dir, synthetic(100, Some(5)), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    for _ in 0..20 {
        if s.state() != SessionState::Recording {
            break;
        }
        s.pump(Duration::from_millis(50)).unwrap();
    }
    assert_eq!(s.state(), SessionState::Encoding);
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::SourceLost(_)
    )));
    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(result.frames, 5);
}

#[test]
fn source_lost_with_no_frames_errors_to_idle() {
    let dir = TempDir::new("source-lost-empty");
    let (mut s, _log) = session(&dir, synthetic(100, Some(0)), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    let spool = s.spool_path().unwrap().to_path_buf();
    assert!(s.pump(Duration::from_millis(50)).is_err());
    assert_eq!(s.state(), SessionState::Idle);
    assert!(!spool.exists());
}

#[test]
fn set_crop_moves_but_size_stays_locked() {
    let dir = TempDir::new("set-crop");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 3);
    s.set_crop(Region::new(200, 150, 999, 999)); // size clamped to take
    pump_n(&mut s, 3);
    s.stop().unwrap();
    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!((result.width, result.height), (160, 90));
    assert_eq!(result.dropped_frames, 0);
}

#[test]
fn invalid_transitions_are_errors() {
    let dir = TempDir::new("invalid");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    assert!(s.stop().is_err());
    assert!(s.pause().is_err());
    assert!(s.resume().is_err());
    assert!(s.encode(&mut |_, _| true).is_err());
    assert!(s
        .reexport_smaller(MakeSmallerMode::Gentle, &mut |_, _| true)
        .is_err());
    assert!(s.discard_take().is_err());
    assert!(s.cancel_discard().is_err());
    // Pump outside recording is a no-op.
    s.pump(Duration::ZERO).unwrap();
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    assert!(s.start(Region::new(0, 0, 160, 90)).is_err());
    assert!(s.encode(&mut |_, _| true).is_err());
    s.cancel_discard().unwrap();
    assert_eq!(s.state(), SessionState::Idle);
}

#[test]
fn recovery_scan_finds_spool() {
    let dir = TempDir::new("recovery");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 12);
    s.stop().unwrap();
    let spool_dir = dir.path().join("spool");
    // Junk that must be ignored.
    std::fs::write(spool_dir.join("junk.clsp"), b"not a spool").unwrap();
    std::fs::write(spool_dir.join("notes.txt"), b"hello").unwrap();

    let offers = scan_recovery(&spool_dir);
    assert_eq!(offers.len(), 1);
    let offer = &offers[0];
    assert_eq!((offer.width, offer.height), (160, 90));
    assert_eq!(offer.frames, 12);
    assert!(offer.clean_end);
    assert!(!offer.truncated);
    assert!(offer.size_bytes > 0);
    assert!(offer.duration >= Duration::from_millis(1000));
    assert_eq!(offer.spool_path, s.spool_path().unwrap());

    assert!(scan_recovery(&dir.path().join("missing")).is_empty());
    s.discard_take().unwrap();
    assert!(scan_recovery(&spool_dir).is_empty());
}

#[test]
fn settings_json_round_trip_with_escaped_path() {
    let settings = Settings {
        fps: 15,
        quality: Quality::Sharp,
        cursor_enabled: false,
        click_highlights: false,
        save_dir: Some(PathBuf::from(
            "C:\\Users\\a \"quoted\"\\Pictures\\CropLoop\\caf\u{e9}",
        )),
        pause_hotkey: "Ctrl+Shift+P".to_string(),
        stop_hotkey: "Alt+F9".to_string(),
        ask_first: true,
        onboarding_seen: true,
    };
    let json = settings.to_json();
    assert!(json.contains("\\\\"), "backslashes escaped: {json}");
    let parsed = Settings::from_json(&json).unwrap();
    assert_eq!(parsed, settings);

    // Defaults round-trip too (save_dir null).
    let defaults = Settings::default();
    assert_eq!(Settings::from_json(&defaults.to_json()).unwrap(), defaults);
    assert_eq!(defaults.fps, 10);
    assert_eq!(defaults.pause_hotkey, "Ctrl+Alt+Shift+P");
    assert_eq!(defaults.stop_hotkey, "Ctrl+Alt+Shift+S");
}

#[test]
fn settings_tolerant_parse_and_file_io() {
    // Missing fields default; unsupported fps clamps to 10.
    let s = Settings::from_json(r#"{"fps": 7, "quality": "small", "unknown": [1,2]}"#).unwrap();
    assert_eq!(s.fps, 10);
    assert_eq!(s.quality, Quality::Small);
    assert!(s.cursor_enabled);
    // Click highlights default on, including for settings files
    // written before the field existed.
    assert!(s.click_highlights);
    assert!(Settings::default().click_highlights);
    let s = Settings::from_json(r#"{"click_highlights": false}"#).unwrap();
    assert!(!s.click_highlights);
    let s = Settings::from_json(r#"{"fps": 20}"#).unwrap();
    assert_eq!(s.fps, 20);
    for fps in [24, 30] {
        let s = Settings::from_json(&format!(r#"{{"fps": {fps}}}"#)).unwrap();
        assert_eq!(s.fps, fps);
        assert!(s.validate().is_ok());
    }
    assert!(Settings::from_json("not json").is_err());
    assert!(Settings::from_json("[1,2,3]").is_err());

    let dir = TempDir::new("settings-io");
    let path = dir.path().join("nested").join("settings.json");
    // Missing file -> defaults; corrupt file -> defaults.
    assert_eq!(Settings::load(&path), Settings::default());
    let settings = Settings {
        fps: 12,
        ask_first: true,
        ..Default::default()
    };
    settings.save(&path).unwrap();
    assert_eq!(Settings::load(&path), settings);
    std::fs::write(&path, "{corrupt").unwrap();
    assert_eq!(Settings::load(&path), Settings::default());

    // Config path shape (host-dependent root, fixed tail).
    if let Some(p) = settings_path() {
        assert!(p.ends_with("CropLoop/settings.json") || p.ends_with("CropLoop\\settings.json"));
        assert_eq!(p.parent().unwrap(), config_dir().unwrap());
    }
}

#[test]
fn hotkey_parsing() {
    let h = parse_hotkey("Ctrl+Alt+Shift+P").unwrap();
    assert!(h.ctrl && h.alt && h.shift && !h.win);
    assert_eq!(h.key, 'P');
    // Case-insensitive, Control/Super aliases, digit keys, spaces.
    let h = parse_hotkey(" control + super + 9 ").unwrap();
    assert!(h.ctrl && h.win && !h.alt && !h.shift);
    assert_eq!(h.key, '9');
    let h = parse_hotkey("alt+f").unwrap();
    assert!(h.alt);
    assert_eq!(h.key, 'F');

    for bad in [
        "",
        "P",           // no modifier
        "Ctrl",        // no key
        "Ctrl+Alt",    // no key
        "Ctrl+P+S",    // two keys
        "Ctrl+PP",     // multi-char key
        "Ctrl+Ctrl+P", // duplicate modifier
        "Meta+P",      // unknown modifier
        "Ctrl++P",     // empty part
        "Ctrl+!",      // non-alphanumeric key
    ] {
        assert!(parse_hotkey(bad).is_none(), "{bad:?} should not parse");
    }
}

#[test]
fn auto_save_naming_and_collision() {
    let dir = TempDir::new("naming");
    // 2023-11-14 22:13:20 UTC.
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let path = auto_save_path(dir.path(), now);
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        "CropLoop_20231114_221320.gif"
    );
    std::fs::write(&path, b"x").unwrap();
    let second = auto_save_path(dir.path(), now);
    assert_eq!(
        second.file_name().unwrap().to_str().unwrap(),
        "CropLoop_20231114_221320-1.gif"
    );
    std::fs::write(&second, b"x").unwrap();
    let third = auto_save_path(dir.path(), now);
    assert_eq!(
        third.file_name().unwrap().to_str().unwrap(),
        "CropLoop_20231114_221320-2.gif"
    );
    // Epoch boundary.
    let epoch = auto_save_path(dir.path(), UNIX_EPOCH);
    assert_eq!(
        epoch.file_name().unwrap().to_str().unwrap(),
        "CropLoop_19700101_000000.gif"
    );
}

#[test]
fn quality_step_down_chain() {
    assert_eq!(quality_step_down(Quality::Sharp), Some(Quality::Balanced));
    assert_eq!(quality_step_down(Quality::Balanced), Some(Quality::Small));
    assert_eq!(quality_step_down(Quality::Small), None);
}

#[test]
fn encode_spool_file_thin_preserves_duration() {
    let dir = TempDir::new("thin");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 20);
    s.stop().unwrap();
    let spool = s.spool_path().unwrap().to_path_buf();
    let full = encode_spool_file(
        &spool,
        &dir.path().join("full.gif"),
        Quality::Small,
        false,
        &mut |_, _| true,
    )
    .unwrap();
    let thin = encode_spool_file(
        &spool,
        &dir.path().join("thin.gif"),
        Quality::Small,
        true,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!(full.duration, thin.duration);
    assert_eq!(full.frames, 20);
    // Thinning reports the frames actually selected, so the
    // result card can recognise the step as progress.
    assert_eq!(thin.frames, 10);
    // Beta.6 Small is full-resolution: thinning drops frames,
    // not dimensions.
    assert_eq!((full.width, full.height), (160, 90));
    assert_eq!((thin.width, thin.height), (160, 90));
    assert_eq!(gif_dims(&thin.gif_path), (160, 90));
    s.discard_take().unwrap();
}

#[test]
fn encode_spool_file_with_settings_uses_settings_not_label() {
    // The settings-aware variant behind make-smaller copies:
    // settings govern scale/dimensions, the quality argument is
    // only the recorded label (Small for both modes).
    let dir = TempDir::new("settings-encode");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 20);
    s.stop().unwrap();
    let spool = s.spool_path().unwrap().to_path_buf();

    let gentle = encode_spool_file_with_settings(
        &spool,
        &dir.path().join("gentle.gif"),
        MakeSmallerMode::Gentle.settings(),
        MakeSmallerMode::Gentle.quality_label(),
        false,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!((gentle.width, gentle.height), (160, 90));
    assert_eq!(gentle.quality, Quality::Small);

    let half = encode_spool_file_with_settings(
        &spool,
        &dir.path().join("half.gif"),
        MakeSmallerMode::HalfDimensions.settings(),
        MakeSmallerMode::HalfDimensions.quality_label(),
        false,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!((half.width, half.height), (80, 45));
    assert_eq!(gif_dims(&half.gif_path), (80, 45));
    assert_eq!(half.quality, Quality::Small);
    assert_eq!(half.region, Region::new(0, 0, 160, 90));
    s.discard_take().unwrap();
}

#[test]
fn explicit_output_path_is_honoured() {
    // Ask-first dialog / future agent front-end path: encode must
    // write exactly there, creating parent folders, and not
    // auto-name a second file in the save dir.
    let dir = TempDir::new("explicit-out");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 10);
    s.stop().unwrap();
    let out = dir.path().join("chosen").join("my demo.gif");
    s.set_output_path(Some(out.clone()));
    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(result.gif_path, out);
    assert!(out.exists());
    assert_eq!(gif_dims(&out), (160, 90));
    let save_dir = dir.path().join("save");
    assert!(
        !save_dir.exists() || std::fs::read_dir(&save_dir).unwrap().next().is_none(),
        "no auto-named file beside the explicit output"
    );
}

#[test]
fn error_codes_and_metadata_json_are_machine_readable() {
    assert_eq!(SessionError::Cancelled.code(), "cancelled");
    assert_eq!(SessionError::Capture("x".into()).code(), "capture_error");
    assert_eq!(
        SessionError::Io(std::io::Error::other("x")).code(),
        "io_error"
    );
    let take = TakeResult {
        gif_path: PathBuf::from("C:\\Users\\a \"q\"\\demo.gif"),
        spool_path: PathBuf::from("/tmp/take.clsp"),
        width: 800,
        height: 450,
        duration: Duration::from_millis(2900),
        dropped_frames: 2,
        frames: 30,
        size_bytes: 12345,
        quality: Quality::Balanced,
        fps: 10,
        region: Region::new(0, 0, 800, 450),
        stop_reason: "user".to_string(),
    };
    let json = take.metadata_json();
    assert!(json.contains("\"width\":800"), "{json}");
    assert!(json.contains("\"duration_ms\":2900"), "{json}");
    assert!(json.contains("\"quality\":\"Balanced\""), "{json}");
    assert!(json.contains("\"fps\":10"), "{json}");
    assert!(json.contains("\"stop_reason\":\"user\""), "{json}");
    // Windows path backslashes and quotes are escaped.
    assert!(
        json.contains("C:\\\\Users\\\\a \\\"q\\\"\\\\demo.gif"),
        "{json}"
    );
}

/// Backend that delivers one frame, then static-screen ticks
/// (`Ok(None)`) forever — the real WGC behaviour on an unchanged
/// desktop.
struct StaticBackend {
    delivered: bool,
    crop: Region,
}

impl croploop_capture::CaptureBackend for StaticBackend {
    fn name(&self) -> &'static str {
        "static-test"
    }
    fn supports_cursor_toggle(&self) -> bool {
        true
    }
    fn start(
        &mut self,
        config: croploop_capture::CaptureConfig,
    ) -> Result<(), croploop_capture::CaptureError> {
        self.crop = config.crop;
        self.delivered = false;
        Ok(())
    }
    fn stop(&mut self) {}
    fn set_crop(&mut self, crop: Region) {
        self.crop = crop;
    }
    fn set_cursor_enabled(&mut self, _enabled: bool) -> Result<(), croploop_capture::CaptureError> {
        Ok(())
    }
    fn next_frame(
        &mut self,
        _timeout: Duration,
    ) -> Result<Option<croploop_capture::Frame>, croploop_capture::CaptureError> {
        if self.delivered {
            return Ok(None);
        }
        self.delivered = true;
        Ok(Some(croploop_capture::Frame {
            region: self.crop,
            pts: Duration::ZERO,
            bgra: vec![128; (self.crop.width * self.crop.height * 4) as usize],
            flags: croploop_capture::FrameFlags::default(),
        }))
    }
    fn stats(&self) -> croploop_capture::CaptureStats {
        Default::default()
    }
    fn stop_reason(&self) -> Option<croploop_capture::StopReason> {
        None
    }
    fn source_info(&self) -> croploop_capture::SourceInfo {
        Default::default()
    }
    fn border_status(&self) -> croploop_capture::BorderStatus {
        croploop_capture::BorderStatus::NotRequested
    }
}

#[test]
fn static_tail_and_safety_stop_use_wall_clock() {
    // One frame, then silence: duration must still advance to the
    // stop clock, and the safety stop must fire on static ticks.
    let dir = TempDir::new("static-tail");
    let config = SessionConfig {
        save_dir: dir.path().join("save"),
        spool_dir: dir.path().join("spool"),
        max_duration: Duration::from_millis(250),
        ..Default::default()
    };
    let log: EventLog = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let mut s = RecordSession::new(
        config,
        StaticBackend {
            delivered: false,
            crop: Region::new(0, 0, 160, 90),
        },
        Box::new(move |event| sink.lock().unwrap().push(event)),
    );
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    s.pump(Duration::from_millis(10)).unwrap(); // the one frame
    std::thread::sleep(Duration::from_millis(300));
    s.pump(Duration::from_millis(10)).unwrap(); // static tick past max
    assert_eq!(s.state(), SessionState::Encoding);
    assert!(has_event(&log, |e| matches!(e, SessionEvent::SafetyStop)));
    let result = s.encode(&mut |_, _| true).unwrap();
    assert!(
        result.duration >= Duration::from_millis(250),
        "static tail preserved: {:?}",
        result.duration
    );
    assert_eq!(result.stop_reason, "safety_stop");
    assert_eq!(result.fps, 10);
    assert_eq!(result.region, Region::new(0, 0, 160, 90));
}

#[test]
fn settings_validate_rules() {
    assert!(Settings::default().validate().is_ok());
    let mut s = Settings {
        fps: 7,
        ..Default::default()
    };
    assert!(s.validate().is_err());
    s.fps = 10;
    s.stop_hotkey = s.pause_hotkey.clone();
    assert!(s.validate().is_err());
    s.stop_hotkey = "Ctrl+Alt+Shift+S".to_string();
    s.save_dir = Some(PathBuf::from("relative/path"));
    assert!(s.validate().is_err());
    s.save_dir = Some(std::env::temp_dir());
    assert!(s.validate().is_ok());
    // Version field is written and tolerated on read.
    assert!(Settings::default().to_json().contains("\"version\": 1"));
}

#[test]
fn noted_clicks_land_in_spool_overlay_and_encode() {
    let dir = TempDir::new("clicks");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 320, 180)).unwrap();
    pump_n(&mut s, 5); // frames at 0..400 ms
    s.note_click(160, 90);
    // Outside the region and (below) while paused: ignored.
    s.note_click(320, 90);
    s.note_click(-1, 0);
    pump_n(&mut s, 5);
    s.pause().unwrap();
    s.note_click(10, 10);
    s.resume().unwrap();
    pump_n(&mut s, 5);
    // Click after the last frame, then Stop: finalize flushes it.
    s.note_click(40, 40);
    s.stop().unwrap();

    let spool = s.spool_path().unwrap().to_path_buf();
    let contents = read_spool_file(&spool).unwrap();
    let clicks: Vec<(u64, (i32, i32))> = contents
        .frames
        .iter()
        .filter(|f| f.overlay.click)
        .map(|f| (f.pts_cs, f.overlay.cursor.unwrap()))
        .collect();
    assert_eq!(clicks.len(), 2, "clicks in spool: {clicks:?}");
    assert_eq!(clicks[0].1, (160, 90));
    assert_eq!(clicks[1].1, (40, 40));
    // Spool timestamps stay monotonic with overlay chunks inline.
    assert!(contents
        .frames
        .windows(2)
        .all(|w| w[0].pts_cs <= w[1].pts_cs));
    // The take still encodes (rings composited at encode time).
    let result = s.encode(&mut |_, _| true).unwrap();
    assert_eq!(gif_dims(&result.gif_path), (320, 180));
    assert!(result.size_bytes > 0);
}

#[test]
fn click_highlights_disabled_records_no_clicks() {
    let dir = TempDir::new("clicks-off");
    let (mut s, _log) = session(&dir, synthetic(100, None), |c| {
        c.click_highlights = false;
    });
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 5);
    s.note_click(80, 45);
    pump_n(&mut s, 5);
    s.stop().unwrap();
    let contents = read_spool_file(s.spool_path().unwrap()).unwrap();
    assert!(contents.frames.iter().all(|f| !f.overlay.click));
    assert_eq!(contents.frames.len(), 10);
}

#[test]
fn overlay_chunks_do_not_shift_timing_or_thinning() {
    // Click overlays between pixel frames are metadata only:
    // encode duration and frame counts match the same take
    // without clicks, thinned or not.
    let dir = TempDir::new("overlay-timing");
    let (mut s, _log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    for _ in 0..10 {
        pump_n(&mut s, 1);
        s.note_click(80, 45);
    }
    pump_n(&mut s, 10);
    s.stop().unwrap();
    let spool = s.spool_path().unwrap().to_path_buf();
    let contents = read_spool_file(&spool).unwrap();
    assert!(contents.frames.iter().any(|f| f.overlay_only));
    let full = encode_spool_file(
        &spool,
        &dir.path().join("full.gif"),
        Quality::Small,
        false,
        &mut |_, _| true,
    )
    .unwrap();
    let thin = encode_spool_file(
        &spool,
        &dir.path().join("thin.gif"),
        Quality::Small,
        true,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!(full.frames, 20);
    assert_eq!(thin.frames, 10);
    assert_eq!(full.duration, thin.duration);
    s.discard_take().unwrap();
}

#[test]
fn missing_end_recovery_keeps_trailing_click_timestamp() {
    // Recovered spool with no End chunk: a pixel frame at 0 cs
    // and a click overlay at 150 cs must recover to 152 cs, not
    // truncate to the last pixel frame (2 cs) when overlay-only
    // entries are removed before delay quantization.
    let dir = TempDir::new("missing-end-click");
    let spool = dir.path().join("recovered.spool");
    let region = Region::new(0, 0, 64, 36);
    {
        let file = create_spool_file(&spool).unwrap();
        let mut writer = SpoolWriter::new(file, region).unwrap();
        let bgra = vec![0x40u8; (64 * 36 * 4) as usize];
        writer
            .write_frame(0, &bgra, OverlayMetadata::default())
            .unwrap();
        writer
            .write_overlay(
                150,
                OverlayMetadata {
                    cursor: Some((32, 18)),
                    click: true,
                },
            )
            .unwrap();
        // No finish(): the End chunk is missing, as after a crash.
    }
    let contents = read_spool_file(&spool).unwrap();
    assert_eq!(contents.stop_pts_cs, None);
    assert!(contents.frames.iter().any(|f| f.overlay_only));
    let result = encode_spool_file(
        &spool,
        &dir.path().join("recovered.gif"),
        Quality::Small,
        false,
        &mut |_, _| true,
    )
    .unwrap();
    assert_eq!(result.frames, 1);
    let secs = result.duration.as_secs_f64();
    assert!((secs - 1.52).abs() < 0.001, "duration {secs}");
}

#[test]
fn overlay_write_failure_stops_capture_and_saves_take() {
    let dir = TempDir::new("overlay-write-fail");
    let (mut s, log) = session(&dir, synthetic(100, None), |_| {});
    s.start(Region::new(0, 0, 160, 90)).unwrap();
    pump_n(&mut s, 5);
    s.note_click(80, 45);
    s.fail_overlay_write = Some("disk full".to_string());
    // The pump that flushes the click stops capture instead of
    // erroring repeatedly while recording continues.
    s.pump(Duration::from_millis(50)).unwrap();
    assert_eq!(s.state(), SessionState::Encoding);
    assert!(has_event(&log, |e| matches!(
        e,
        SessionEvent::SpoolStop(m) if m.contains("disk full")
    )));
    // Further pumps are no-ops and the take so far encodes.
    s.pump(Duration::from_millis(50)).unwrap();
    let result = s.encode(&mut |_, _| true).unwrap();
    assert!(result.frames >= 5);
    assert_eq!(result.stop_reason, "spool_error");
}
