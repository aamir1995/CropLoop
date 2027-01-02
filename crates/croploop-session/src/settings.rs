//! Persisted user settings and hotkey parsing.
//!
//! Settings are hand-rolled JSON (no serde in the engine crates):
//! a small tolerant parser reads what [`Settings::to_json`] writes
//! and survives hand edits — missing or mistyped fields fall back
//! to defaults, and an fps outside the supported set
//! (5/10/12/15/20/24/30) is clamped to 10 rather than rejected, so a
//! corrupt settings file can never block recording.

use std::path::PathBuf;

use croploop_encode::Quality;

use crate::SessionError;

/// Frame rates the UI offers; anything else in a settings file is
/// clamped to 10 on load.
pub(crate) const SUPPORTED_FPS: [u32; 7] = [5, 10, 12, 15, 20, 24, 30];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub fps: u32,
    pub quality: Quality,
    pub cursor_enabled: bool,
    /// Composite an expanding ring at each click point into the
    /// GIF at encode time (clicks are stored as spool overlay
    /// metadata while recording). Default on; absent in older
    /// settings files -> on.
    pub click_highlights: bool,
    /// `None` means "use the platform default save folder".
    pub save_dir: Option<PathBuf>,
    pub pause_hotkey: String,
    pub stop_hotkey: String,
    /// Ask where to save before encoding instead of auto-saving.
    pub ask_first: bool,
    /// First-run welcome/help has been shown and dismissed.
    /// Absent in older settings files -> false, so upgraders see
    /// the welcome once.
    pub onboarding_seen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: 10,
            quality: Quality::Balanced,
            cursor_enabled: true,
            click_highlights: true,
            save_dir: None,
            pause_hotkey: "Ctrl+Alt+Shift+P".to_string(),
            stop_hotkey: "Ctrl+Alt+Shift+S".to_string(),
            ask_first: false,
            onboarding_seen: false,
        }
    }
}

fn quality_name(q: Quality) -> &'static str {
    match q {
        Quality::Small => "Small",
        Quality::Balanced => "Balanced",
        Quality::Sharp => "Sharp",
    }
}

fn parse_quality(s: &str) -> Option<Quality> {
    match s.to_ascii_lowercase().as_str() {
        "small" => Some(Quality::Small),
        "balanced" => Some(Quality::Balanced),
        "sharp" => Some(Quality::Sharp),
        _ => None,
    }
}

/// JSON string escaping: quotes, backslashes (Windows paths) and
/// control characters. Non-ASCII passes through as UTF-8.
fn escape_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Settings {
    pub fn to_json(&self) -> String {
        // Version first; the tolerant parser ignores unknown
        // fields, so older builds read newer files safely.
        let mut s = String::from("{\n  \"version\": 1,\n");
        s.push_str(&format!("  \"fps\": {},\n", self.fps));
        s.push_str(&format!(
            "  \"quality\": \"{}\",\n",
            quality_name(self.quality)
        ));
        s.push_str(&format!("  \"cursor_enabled\": {},\n", self.cursor_enabled));
        s.push_str(&format!(
            "  \"click_highlights\": {},\n",
            self.click_highlights
        ));
        s.push_str("  \"save_dir\": ");
        match &self.save_dir {
            Some(dir) => escape_json_string(&dir.to_string_lossy(), &mut s),
            None => s.push_str("null"),
        }
        s.push_str(",\n  \"pause_hotkey\": ");
        escape_json_string(&self.pause_hotkey, &mut s);
        s.push_str(",\n  \"stop_hotkey\": ");
        escape_json_string(&self.stop_hotkey, &mut s);
        s.push_str(&format!(",\n  \"ask_first\": {},\n", self.ask_first));
        s.push_str(&format!(
            "  \"onboarding_seen\": {}\n}}\n",
            self.onboarding_seen
        ));
        s
    }

    /// Tolerant parse: unknown fields are ignored, missing or
    /// mistyped fields keep their defaults, and an unsupported fps
    /// is clamped to 10. Only syntactically invalid JSON (or a
    /// top level that is not an object) is an error.
    pub fn from_json(text: &str) -> Result<Settings, SessionError> {
        let value = JsonParser::new(text)
            .parse()
            .map_err(|e| SessionError::InvalidState(format!("invalid settings JSON: {e}")))?;
        let Json::Object(fields) = value else {
            return Err(SessionError::InvalidState(
                "invalid settings JSON: top level is not an object".to_string(),
            ));
        };
        let mut settings = Settings::default();
        for (key, value) in &fields {
            match (key.as_str(), value) {
                ("fps", Json::Num(n)) => {
                    let fps = n.round() as i64;
                    settings.fps = if fps > 0 && SUPPORTED_FPS.contains(&(fps as u32)) {
                        fps as u32
                    } else {
                        10 // clamp unsupported fps to the default
                    };
                }
                ("quality", Json::Str(s)) => {
                    if let Some(q) = parse_quality(s) {
                        settings.quality = q;
                    }
                }
                ("cursor_enabled", Json::Bool(b)) => settings.cursor_enabled = *b,
                ("click_highlights", Json::Bool(b)) => settings.click_highlights = *b,
                ("save_dir", Json::Str(s)) if !s.is_empty() => {
                    settings.save_dir = Some(PathBuf::from(s));
                }
                ("save_dir", Json::Null) => settings.save_dir = None,
                ("pause_hotkey", Json::Str(s)) if !s.is_empty() => {
                    settings.pause_hotkey = s.clone();
                }
                ("stop_hotkey", Json::Str(s)) if !s.is_empty() => {
                    settings.stop_hotkey = s.clone();
                }
                ("ask_first", Json::Bool(b)) => settings.ask_first = *b,
                ("onboarding_seen", Json::Bool(b)) => settings.onboarding_seen = *b,
                _ => {} // unknown or mistyped field: keep the default
            }
        }
        Ok(settings)
    }

    /// Validate settings a front-end is about to persist. Shared
    /// by the GUI today and CLI/agent front-ends later, so the
    /// rules live in one place. Loading stays tolerant (never
    /// blocks startup); saving is strict.
    pub fn validate(&self) -> Result<(), String> {
        if !SUPPORTED_FPS.contains(&self.fps) {
            return Err(format!(
                "unsupported fps {} (use 5, 10, 12, 15, 20, 24 or 30)",
                self.fps
            ));
        }
        if parse_hotkey(&self.pause_hotkey).is_none() {
            return Err(format!("invalid pause hotkey {:?}", self.pause_hotkey));
        }
        if parse_hotkey(&self.stop_hotkey).is_none() {
            return Err(format!("invalid stop hotkey {:?}", self.stop_hotkey));
        }
        if self
            .pause_hotkey
            .trim()
            .eq_ignore_ascii_case(self.stop_hotkey.trim())
        {
            return Err("pause and stop hotkeys must be different".to_string());
        }
        if let Some(dir) = &self.save_dir {
            if dir.as_os_str().is_empty() {
                return Err("save folder must not be empty".to_string());
            }
            if !dir.is_absolute() {
                return Err(format!("save folder {dir:?} must be an absolute path"));
            }
        }
        Ok(())
    }

    /// Load from `path`; a missing or corrupt file yields defaults
    /// (settings must never block startup).
    pub fn load(path: &std::path::Path) -> Settings {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| Settings::from_json(&text).ok())
            .unwrap_or_default()
    }

    /// Save to `path`, creating parent directories. Atomic via
    /// temp file + rename, so a crash cannot truncate settings.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let temp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&temp, self.to_json())?;
        if let Err(e) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        Ok(())
    }
}

/// Per-OS config directory for CropLoop:
/// Windows `%APPDATA%\CropLoop`, macOS
/// `~/Library/Application Support/CropLoop`, Linux
/// `~/.config/CropLoop`.
pub fn config_dir() -> Option<PathBuf> {
    if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(|base| PathBuf::from(base).join("CropLoop"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("CropLoop")
        })
    } else {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("CropLoop"))
    }
}

/// `config_dir()/settings.json`, when a config dir is known.
pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("settings.json"))
}

/// A parsed global hotkey such as `Ctrl+Alt+Shift+P`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Windows key / Super / Command-class modifier.
    pub win: bool,
    /// Uppercase alphanumeric key.
    pub key: char,
}

/// Parse `Ctrl+Alt+Shift+P`-style hotkeys. Case-insensitive;
/// modifiers are Ctrl/Control, Alt, Shift and Win/Super; exactly
/// one single alphanumeric key is required, plus at least one
/// modifier (a bare letter would swallow normal typing).
pub fn parse_hotkey(s: &str) -> Option<Hotkey> {
    let mut hotkey = Hotkey {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        key: '\0',
    };
    let mut modifiers = 0u32;
    let mut keys = 0u32;
    for part in s.split('+') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => {
                if hotkey.ctrl {
                    return None;
                }
                hotkey.ctrl = true;
                modifiers += 1;
            }
            "alt" => {
                if hotkey.alt {
                    return None;
                }
                hotkey.alt = true;
                modifiers += 1;
            }
            "shift" => {
                if hotkey.shift {
                    return None;
                }
                hotkey.shift = true;
                modifiers += 1;
            }
            "win" | "super" => {
                if hotkey.win {
                    return None;
                }
                hotkey.win = true;
                modifiers += 1;
            }
            _ => {
                let mut chars = part.chars();
                let c = chars.next()?;
                if chars.next().is_some() || !c.is_ascii_alphanumeric() {
                    return None;
                }
                keys += 1;
                hotkey.key = c.to_ascii_uppercase();
            }
        }
    }
    if modifiers == 0 || keys != 1 {
        return None;
    }
    Some(hotkey)
}

// --- Minimal JSON parser (objects, arrays, strings, numbers,
// booleans, null) — just enough for settings files. ---

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    /// Parsed for validity; settings never use array values.
    Array,
    Object(Vec<(String, Json)>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn parse(&mut self) -> Result<Json, String> {
        let value = self.value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing characters at byte {}", self.pos));
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Result<u8, String> {
        self.skip_ws();
        self.bytes
            .get(self.pos)
            .copied()
            .ok_or_else(|| "unexpected end of input".to_string())
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek()? == byte {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at byte {}", byte as char, self.pos))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            other => Err(format!(
                "unexpected character '{}' at byte {}",
                other as char, self.pos
            )),
        }
    }

    fn literal(&mut self, text: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Ok(value)
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
        {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number".to_string())?;
        text.parse::<f64>()
            .map(Json::Num)
            .map_err(|_| format!("invalid number '{text}'"))
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let byte = *self
                .bytes
                .get(self.pos)
                .ok_or_else(|| "unterminated string".to_string())?;
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.unicode_escape()?),
                        _ => return Err(format!("invalid escape at byte {}", self.pos)),
                    }
                }
                _ => {
                    // Copy the full UTF-8 sequence for this byte.
                    let start = self.pos - 1;
                    let len = utf8_len(byte);
                    let end = (start + len).min(self.bytes.len());
                    let chunk = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| "invalid UTF-8 in string".to_string())?;
                    out.push_str(chunk);
                    self.pos = end;
                }
            }
        }
    }

    fn unicode_escape(&mut self) -> Result<char, String> {
        let hi = self.hex4()?;
        if (0xd800..0xdc00).contains(&hi) {
            // High surrogate: expect a following \uXXXX low surrogate.
            if self.bytes[self.pos..].starts_with(b"\\u") {
                self.pos += 2;
                let lo = self.hex4()?;
                if (0xdc00..0xe000).contains(&lo) {
                    let cp = 0x1_0000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                    return char::from_u32(cp).ok_or_else(|| "invalid surrogate pair".into());
                }
            }
            return Err("unpaired surrogate in string escape".to_string());
        }
        char::from_u32(hi).ok_or_else(|| "invalid unicode escape".to_string())
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated unicode escape".to_string());
        }
        let text = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid unicode escape".to_string())?;
        self.pos += 4;
        u32::from_str_radix(text, 16).map_err(|_| "invalid unicode escape".to_string())
    }

    fn object(&mut self) -> Result<Json, String> {
        self.expect(b'{')?;
        let mut fields = Vec::new();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Ok(Json::Object(fields));
        }
        loop {
            let key = self.string()?;
            self.expect(b':')?;
            let value = self.value()?;
            fields.push((key, value));
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Ok(Json::Object(fields));
                }
                other => {
                    return Err(format!(
                        "expected ',' or '}}' but found '{}' at byte {}",
                        other as char, self.pos
                    ))
                }
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.expect(b'[')?;
        if self.peek()? == b']' {
            self.pos += 1;
            return Ok(Json::Array);
        }
        loop {
            self.value()?;
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Ok(Json::Array);
                }
                other => {
                    return Err(format!(
                        "expected ',' or ']' but found '{}' at byte {}",
                        other as char, self.pos
                    ))
                }
            }
        }
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}
