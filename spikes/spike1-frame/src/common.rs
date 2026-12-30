//! Shared geometry + result reporting for the Spike 1 probe.
//!
//! Geometry is defined once, in a top-left-origin coordinate space, and each
//! platform probe maps it onto its own window system (macOS flips Y).
//! The frame's outer rect includes a toolbar strip at the top; the interior
//! "hole" is the recorded area that clicks must pass through.

/// Target ("the app being recorded") window rect: x, y, w, h.
pub const TARGET: (i32, i32, i32, i32) = (100, 100, 800, 600);
/// Frame outer rect (border + toolbar), inside the target.
pub const FRAME: (i32, i32, i32, i32) = (200, 180, 500, 440);
/// Border thickness in px.
pub const BORDER: i32 = 8;
/// Toolbar strip height at the top of the frame, outside the hole.
pub const TOOLBAR_H: i32 = 40;

/// Interior hole rect (the click-through area): x, y, w, h.
pub fn hole() -> (i32, i32, i32, i32) {
    let (fx, fy, fw, fh) = FRAME;
    (
        fx + BORDER,
        fy + TOOLBAR_H + BORDER,
        fw - 2 * BORDER,
        fh - TOOLBAR_H - 2 * BORDER,
    )
}

/// 100 interior click points on a 10x10 grid inside the hole, kept a few px
/// away from the border so a point never straddles the edge.
pub fn interior_points() -> Vec<(i32, i32)> {
    let (hx, hy, hw, hh) = hole();
    let mut pts = Vec::with_capacity(100);
    for row in 0..10 {
        for col in 0..10 {
            let x = hx + 4 + (hw - 8) * col / 9;
            let y = hy + 4 + (hh - 8) * row / 9;
            pts.push((x, y));
        }
    }
    pts
}

/// A point on the left border (must be received by the frame).
pub fn border_point() -> (i32, i32) {
    (FRAME.0 + BORDER / 2, FRAME.1 + FRAME.3 / 2)
}

/// A point on the toolbar strip (must be received by the frame).
pub fn toolbar_point() -> (i32, i32) {
    (FRAME.0 + FRAME.2 / 2, FRAME.1 + TOOLBAR_H / 2)
}

/// A point outside the frame, used for the fast-entry clicks: the cursor
/// teleports from here straight to an interior point and clicks in the same
/// input batch, so a cursor-polling implementation cannot pass trivially
/// (plan §4).
pub fn outside_point() -> (i32, i32) {
    (40, 40)
}

#[derive(Default)]
pub struct Result {
    pub platform: &'static str,
    /// "sendinput" (Windows), "cgevent" or "hit_test_fallback" (macOS).
    pub method: &'static str,
    pub interior_clicks_sent: u32,
    pub interior_clicks_received_by_target: u32,
    pub border_clicks_sent: u32,
    pub border_clicks_received_by_frame: u32,
    pub toolbar_clicks_sent: u32,
    pub toolbar_clicks_received_by_frame: u32,
    /// Window-at-point diagnostics: does the OS hit-test agree that the
    /// interior belongs to the target and border/toolbar to the frame?
    pub hit_test_interior_is_target: bool,
    pub hit_test_border_is_frame: bool,
    pub hit_test_toolbar_is_frame: bool,
    /// Windows: process private bytes. macOS: peak RSS (ru_maxrss).
    pub memory_mb: f64,
    pub memory_kind: &'static str,
    pub notes: Vec<String>,
}

impl Result {
    /// Plan §4 pass bar for the part CI can prove: 0 dropped interior
    /// clicks out of 100, border/toolbar clicks land on the frame, and
    /// idle memory within the 60 MB budget.
    pub fn passed(&self) -> bool {
        let clicks_ok = if self.method == "hit_test_fallback" {
            self.hit_test_interior_is_target
                && self.hit_test_border_is_frame
                && self.hit_test_toolbar_is_frame
        } else {
            self.interior_clicks_received_by_target == self.interior_clicks_sent
                && self.interior_clicks_sent == 100
                && self.border_clicks_received_by_frame == self.border_clicks_sent
                && self.toolbar_clicks_received_by_frame == self.toolbar_clicks_sent
        };
        clicks_ok && self.memory_mb <= 60.0
    }

    pub fn to_json(&self) -> String {
        let notes = self
            .notes
            .iter()
            .map(|n| format!("\"{}\"", n.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{{\n  \"spike\": \"spike1-frame\",\n  \"platform\": \"{}\",\n  \"method\": \"{}\",\n  \"passed\": {},\n  \"interior_clicks_sent\": {},\n  \"interior_clicks_received_by_target\": {},\n  \"interior_clicks_dropped\": {},\n  \"border_clicks_sent\": {},\n  \"border_clicks_received_by_frame\": {},\n  \"toolbar_clicks_sent\": {},\n  \"toolbar_clicks_received_by_frame\": {},\n  \"hit_test_interior_is_target\": {},\n  \"hit_test_border_is_frame\": {},\n  \"hit_test_toolbar_is_frame\": {},\n  \"memory_mb\": {:.2},\n  \"memory_kind\": \"{}\",\n  \"memory_budget_mb\": 60,\n  \"notes\": [{}]\n}}",
            self.platform,
            self.method,
            self.passed(),
            self.interior_clicks_sent,
            self.interior_clicks_received_by_target,
            self.interior_clicks_sent
                .saturating_sub(self.interior_clicks_received_by_target),
            self.border_clicks_sent,
            self.border_clicks_received_by_frame,
            self.toolbar_clicks_sent,
            self.toolbar_clicks_received_by_frame,
            self.hit_test_interior_is_target,
            self.hit_test_border_is_frame,
            self.hit_test_toolbar_is_frame,
            self.memory_mb,
            self.memory_kind,
            notes,
        )
    }
}

/// Emit the JSON to stdout and, if `--out <path>` was given, to that file.
/// Returns the process exit code: 0 on pass, 1 on fail.
pub fn emit(result: &Result) -> i32 {
    let json = result.to_json();
    println!("{json}");
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(path) = args.get(i + 1) {
            if let Err(e) = std::fs::write(path, &json) {
                eprintln!("warning: could not write {path}: {e}");
            }
        }
    }
    if result.passed() {
        0
    } else {
        1
    }
}
