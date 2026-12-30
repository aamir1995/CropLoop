//! Shared report shape for the Spike 3 probe.
//!
//! Findings are data (Spike 2 model): the probe exits 0 when detection
//! completed, even if capture was blocked by the environment (no
//! permission, headless session, consent dialog). Non-zero only if the
//! probe itself is broken (1) or run on an unsupported platform (2).
//! The `verdict` field distinguishes:
//!   "proven"                 - frames actually captured + cropped
//!   "blocked_by_environment" - API present, environment said no
//!   "failed"                 - API absent/broken in a way that matters
//!   "unsupported"            - not Windows/macOS

use std::time::Instant;

pub struct Report {
    pub platform: &'static str,
    pub method: &'static str,
    pub verdict: &'static str,
    /// (key, pre-rendered JSON value) pairs, in insertion order.
    pub findings: Vec<(String, String)>,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
}

#[allow(dead_code)] // platform probes use these; Linux stub does not
impl Report {
    pub fn new(platform: &'static str, method: &'static str) -> Self {
        Report {
            platform,
            method,
            verdict: "failed",
            findings: Vec::new(),
            errors: Vec::new(),
            notes: Vec::new(),
        }
    }

    pub fn finding_str(&mut self, key: &str, value: &str) {
        self.findings
            .push((key.to_string(), format!("\"{}\"", escape(value))));
    }
    /// Insert or replace a string finding (e.g. last_stage checkpoints).
    pub fn set_finding_str(&mut self, key: &str, value: &str) {
        let rendered = format!("\"{}\"", escape(value));
        if let Some(slot) = self.findings.iter_mut().find(|(k, _)| k == key) {
            slot.1 = rendered;
        } else {
            self.findings.push((key.to_string(), rendered));
        }
    }
    pub fn finding_bool(&mut self, key: &str, value: bool) {
        self.findings.push((key.to_string(), value.to_string()));
    }
    pub fn finding_num(&mut self, key: &str, value: impl std::fmt::Display) {
        self.findings.push((key.to_string(), value.to_string()));
    }
    pub fn error(&mut self, msg: impl Into<String>) {
        self.errors.push(msg.into());
    }
    pub fn note(&mut self, msg: impl Into<String>) {
        self.notes.push(msg.into());
    }

    pub fn to_json(&self) -> String {
        let findings = self
            .findings
            .iter()
            .map(|(k, v)| format!("    \"{}\": {}", escape(k), v))
            .collect::<Vec<_>>()
            .join(",\n");
        let errors = self
            .errors
            .iter()
            .map(|e| format!("\"{}\"", escape(e)))
            .collect::<Vec<_>>()
            .join(", ");
        let notes = self
            .notes
            .iter()
            .map(|n| format!("\"{}\"", escape(n)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{{\n  \"spike\": \"spike3-capture\",\n  \"platform\": \"{}\",\n  \"method\": \"{}\",\n  \"verdict\": \"{}\",\n  \"findings\": {{\n{}\n  }},\n  \"errors\": [{}],\n  \"notes\": [{}]\n}}",
            self.platform, self.method, self.verdict, findings, errors, notes
        )
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Stage checkpoint: flushed stderr marker + partial JSON written to
/// `--out <path>` if given, so a crash in the next risky call still
/// leaves a result file naming the stage that was about to run.
#[allow(dead_code)]
pub fn checkpoint(report: &mut Report, stage: &str) {
    use std::io::Write;
    report.set_finding_str("last_stage", stage);
    eprintln!("[spike3] stage: {stage}");
    let _ = std::io::stderr().flush();
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(path) = args.get(i + 1) {
            let _ = std::fs::write(path, report.to_json());
        }
    }
}

/// Emit JSON to stdout and `--out <path>` if given. Exit code: 0 when
/// detection completed (proven or blocked_by_environment), 1 on failed.
pub fn emit(report: &Report) -> i32 {
    let json = report.to_json();
    println!("{json}");
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(path) = args.get(i + 1) {
            if let Err(e) = std::fs::write(path, &json) {
                eprintln!("warning: could not write {path}: {e}");
            }
        }
    }
    match report.verdict {
        "proven" | "blocked_by_environment" => 0,
        "unsupported" => 2,
        _ => 1,
    }
}

/// CPU crop of a BGRA/RGBA frame: copy a `cw`x`ch` region at (x, y)
/// (clamped inside the frame) into a fresh buffer, as the product's
/// dynamic crop would. Returns (microseconds, checksum) so the copy
/// cannot be optimised away and identical frames are detectable.
#[allow(dead_code)]
pub fn crop_timed(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    x: u32,
    y: u32,
    cw: u32,
    ch: u32,
) -> (u128, u64) {
    let cw = cw.min(width);
    let ch = ch.min(height);
    let x = x.min(width.saturating_sub(cw));
    let y = y.min(height.saturating_sub(ch));
    let start = Instant::now();
    let mut dst = vec![0u8; (cw * ch * 4) as usize];
    for row in 0..ch as usize {
        let s = (y as usize + row) * stride + x as usize * 4;
        let d = row * cw as usize * 4;
        dst[d..d + cw as usize * 4].copy_from_slice(&src[s..s + cw as usize * 4]);
    }
    let micros = start.elapsed().as_micros();
    let checksum = dst.iter().fold(0u64, |a, &b| a.wrapping_add(b as u64));
    (micros, checksum)
}

/// Moving crop origin for frame `i`: the frame "moves" mid-recording,
/// so the crop window slides across the source (dynamic crop, plan §6).
#[allow(dead_code)]
pub fn moving_origin(i: u32, width: u32, height: u32, cw: u32, ch: u32) -> (u32, u32) {
    let max_x = width.saturating_sub(cw).max(1);
    let max_y = height.saturating_sub(ch).max(1);
    ((i * 37) % max_x, (i * 23) % max_y)
}
