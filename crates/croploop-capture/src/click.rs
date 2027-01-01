//! Click detection for click highlights (beta.5).
//!
//! Polling, not a low-level mouse hook: the record loop already
//! wakes every ~16 ms, so sampling the button state there adds no
//! thread, no message pump and nothing in the OS input path that
//! can add latency or be silently removed by the hook timeout.
//! The trade-off is temporal resolution — a press shorter than
//! the poll gap (~16–32 ms in the controller loop) can be missed;
//! human clicks are far longer than that. Edge detection is on
//! the "currently down" bit only; the "pressed since last call"
//! bit of `GetAsyncKeyState` is documented as unreliable and is
//! deliberately not used.
//!
//! Windows first: other platforms poll as "no click" until their
//! capture stages land, so callers need no `cfg` of their own.

/// Rising-edge detection over the three mouse buttons, kept
/// platform-independent so it is unit-testable anywhere.
#[derive(Debug, Clone, Copy, Default)]
struct ButtonEdges {
    down: [bool; 3],
}

impl ButtonEdges {
    /// Seed with the current state without reporting an edge, so
    /// a button already held when recording starts (the Record
    /// click itself) or resumes is not counted as a fresh click.
    fn seed(&mut self, down: [bool; 3]) {
        self.down = down;
    }

    /// True when any button transitioned up -> down since the
    /// last sample. Simultaneous buttons are one click point.
    fn update(&mut self, down: [bool; 3]) -> bool {
        let pressed = down.iter().zip(&self.down).any(|(now, was)| *now && !*was);
        self.down = down;
        pressed
    }
}

/// Polls the mouse buttons and reports fresh clicks in screen
/// coordinates (physical pixels, the same space the frame's
/// region uses — both come from the OS cursor position under the
/// process's DPI awareness).
#[derive(Debug, Default)]
pub struct ClickPoller {
    edges: ButtonEdges,
}

impl ClickPoller {
    pub fn new() -> Self {
        let mut poller = Self::default();
        poller.reset();
        poller
    }

    /// Re-seed from the buttons' current state: call when
    /// recording starts and resumes, so the click that pressed
    /// Record/Resume (possibly still held) never becomes a
    /// highlight.
    pub fn reset(&mut self) {
        self.edges.seed(buttons_down());
    }

    /// `Some((x, y))` in screen coordinates when a button was
    /// newly pressed since the last poll, else `None`.
    pub fn poll(&mut self) -> Option<(i32, i32)> {
        if self.edges.update(buttons_down()) {
            cursor_pos()
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn buttons_down() -> [bool; 3] {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    // High bit = currently down. Swapped primary/secondary
    // buttons are already reflected in VK_LBUTTON/VK_RBUTTON.
    let down = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| unsafe {
        GetAsyncKeyState(i32::from(vk.0)) & (0x8000u16 as i16) != 0
    };
    [down(VK_LBUTTON), down(VK_RBUTTON), down(VK_MBUTTON)]
}

#[cfg(windows)]
fn cursor_pos() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    // Failure (no desktop / locked session) drops the click
    // rather than highlighting a guessed point.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

#[cfg(not(windows))]
fn buttons_down() -> [bool; 3] {
    [false; 3]
}

#[cfg(not(windows))]
fn cursor_pos() -> Option<(i32, i32)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_fire_once_per_press() {
        let mut edges = ButtonEdges::default();
        assert!(!edges.update([false, false, false]));
        assert!(edges.update([true, false, false])); // left down
        assert!(!edges.update([true, false, false])); // held
        assert!(!edges.update([false, false, false])); // released
        assert!(edges.update([false, true, false])); // right down
                                                     // Second button joining while the first is held is a
                                                     // fresh press; releasing both is not.
        assert!(edges.update([true, true, false]));
        assert!(!edges.update([false, false, false]));
        assert!(edges.update([false, false, true])); // middle
    }

    #[test]
    fn seeding_suppresses_a_held_button() {
        // Record/Resume click still held at reset: no edge until
        // it is released and pressed again.
        let mut edges = ButtonEdges::default();
        edges.seed([true, false, false]);
        assert!(!edges.update([true, false, false]));
        assert!(!edges.update([false, false, false]));
        assert!(edges.update([true, false, false]));
    }
}
