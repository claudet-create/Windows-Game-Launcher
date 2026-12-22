//! The lines `wgl-fg.exe` prints on stdout for WGL: `ready` once its window is up, then
//! `fps <real> <shown> [mode]` once a second, and `shown` each time the copy reappears after
//! alt-tab.

use serde::Serialize;

use crate::db::settings::FgMode;

/// Frames per second: captured from the game, and shown on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct FgFps {
    pub real: u32,
    pub shown: u32,
    /// The frame generation mode running now: `Off` while paused, `None` when it isn't turned on.
    pub mode: Option<FgMode>,
}

impl FgFps {
    /// What a count of a game's frames means while NVIDIA Smooth Motion adds one after each real one.
    // shortcut: a count stops at the screen's refresh rate, so above it the real rate reads low; ask the driver if that matters
    pub fn with_smooth_motion(self) -> FgFps {
        FgFps { real: self.real.div_ceil(2), shown: self.real, mode: Some(FgMode::X2) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    /// The first picture is on screen.
    Ready,
    /// The copy is back on screen after the user switched back to the game.
    Shown,
    Fps(FgFps),
}

/// The helper's exit code when the game window has gone (WGL looks for it again).
pub const EXIT_WINDOW_GONE: i32 = 2;

pub fn stats_line(f: FgFps) -> String {
    let mode = f.mode.map(|m| format!(" {}", m.as_str())).unwrap_or_default();
    format!("fps {} {}{mode}", f.real, f.shown)
}

pub fn parse_line(line: &str) -> Option<Line> {
    let mut words = line.trim_end().split(' ');
    match (words.next()?, words.next(), words.next(), words.next()) {
        ("ready", None, None, None) => Some(Line::Ready),
        ("shown", None, None, None) => Some(Line::Shown),
        ("fps", Some(r), Some(s), mode) => {
            let mode = mode.map(|m| FgMode::parse(m).ok_or(())).transpose().ok()?;
            Some(Line::Fps(FgFps { real: r.parse().ok()?, shown: s.parse().ok()?, mode }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_motion_makes_every_second_frame() {
        let counted = |real| FgFps { real, shown: real, mode: None }.with_smooth_motion();
        assert_eq!(counted(120), FgFps { real: 60, shown: 120, mode: Some(FgMode::X2) });
        assert_eq!(counted(0).real, 0);
    }

    #[test]
    fn protocol_round_trips() {
        for (f, line) in [
            (FgFps { real: 60, shown: 60, mode: None }, "fps 60 60"),
            (FgFps { real: 60, shown: 120, mode: Some(FgMode::X2) }, "fps 60 120 x2"),
            (FgFps { real: 80, shown: 80, mode: Some(FgMode::Off) }, "fps 80 80 off"),
        ] {
            assert_eq!(stats_line(f), line);
            assert_eq!(parse_line(line), Some(Line::Fps(f)));
            assert_eq!(parse_line(&format!("{line}\r")), Some(Line::Fps(f)));
        }
        assert_eq!(parse_line("fps 60 120 x9"), None);
        assert_eq!(parse_line("ready"), Some(Line::Ready));
        assert_eq!(parse_line("ready\r"), Some(Line::Ready));
        assert_eq!(parse_line("shown"), Some(Line::Shown));
        assert_eq!(parse_line("fps 60"), None);
        assert_eq!(parse_line("fps a b"), None);
        assert_eq!(parse_line("hello"), None);
    }
}
