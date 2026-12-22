//! The `wgl-fg.exe` helper: captures a game's window and shows it full-screen, upscaled.
//! WGL starts it per game (see `crate::framegen`); it runs outside the game's Job Object.

#[cfg(windows)]
pub mod capture;
pub mod fsr;
#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub mod history;
#[cfg(windows)]
pub mod interp;
#[cfg(windows)]
pub mod output;
pub mod pace;
#[cfg(windows)]
pub mod run;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::db::settings::FgMode;

/// What WGL passes on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub hwnd: isize,
    pub wgl_pid: u32,
    pub sharpness: u32,
    pub generate: FgMode,
    pub upscale: bool,
    /// Frames per second to aim for with generated frames (0: as many as the screen shows).
    pub target: u32,
    pub quality: interp::Quality,
    pub log_dir: PathBuf,
}

/// `--hwnd <n> --wgl-pid <n> --sharpness <0-100> --log-dir <path> [--generate <FgMode>]
/// [--upscale on|off] [--occlusion on|off] [--adaptive on|off] [--text-guard on|off] [--focus on|off]
/// [--target <fps>]` (the first item is the exe).
pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let value = |flag: &str| -> Result<&str, String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
            .ok_or_else(|| format!("missing {flag}"))
    };
    let number = |flag: &str| -> Result<i64, String> { value(flag)?.parse().map_err(|_| format!("{flag} isn't a number")) };
    let sharpness = number("--sharpness")?;
    if !(0..=100).contains(&sharpness) {
        return Err("--sharpness must be 0 to 100".into());
    }
    let generate = match value("--generate") {
        Err(_) => FgMode::Off,
        Ok(v) => FgMode::parse(v).ok_or_else(|| format!("--generate can't be {v}"))?,
    };
    Ok(Args {
        hwnd: number("--hwnd")? as isize,
        wgl_pid: u32::try_from(number("--wgl-pid")?).map_err(|_| "--wgl-pid is out of range".to_string())?,
        sharpness: sharpness as u32,
        generate,
        upscale: value("--upscale") != Ok("off"),
        target: number("--target").unwrap_or(0).clamp(0, 1000) as u32,
        quality: interp::Quality { focus: value("--focus") == Ok("on"), occlusion: value("--occlusion") == Ok("on"), adaptive: value("--adaptive") == Ok("on"), text_guard: value("--text-guard") == Ok("on") },
        log_dir: PathBuf::from(value("--log-dir")?),
    })
}

impl Args {
    /// Nothing to draw: the helper only reports the game's frame rate.
    pub fn only_counts(&self) -> bool {
        !self.upscale && self.generate == FgMode::Off
    }
}

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// The largest `src`-shaped rectangle centred in `dst` (black bars fill the rest).
pub fn fit(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    if src_w == 0 || src_h == 0 {
        return Rect::default();
    }
    let (sw, sh, dw, dh) = (src_w as u64, src_h as u64, dst_w as u64, dst_h as u64);
    let (w, h) = if dw * sh <= dh * sw { (dw, dw * sh / sw) } else { (dh * sw / sh, dh) };
    Rect { x: ((dw - w) / 2) as i32, y: ((dh - h) / 2) as i32, w: w as u32, h: h as u32 }
}

/// Where the client area (no title bar or borders) sits inside a captured window frame.
/// Both rectangles are `(left, top, right, bottom)` in screen pixels.
pub fn crop(frame: (i32, i32, i32, i32), client: (i32, i32, i32, i32)) -> Rect {
    let (l, t) = (client.0.max(frame.0), client.1.max(frame.1));
    let (r, b) = (client.2.min(frame.2), client.3.min(frame.3));
    Rect { x: l - frame.0, y: t - frame.1, w: (r - l).max(0) as u32, h: (b - t).max(0) as u32 }
}

/// Whether the copy (`dst`, on the monitor at `monitor_origin`) doesn't sit exactly over the game's
/// client area: then the real pointer would be in the wrong place, so it is taken over.
pub fn needs_takeover(dst: Rect, monitor_origin: (i32, i32), client: (i32, i32, i32, i32)) -> bool {
    let (x, y) = (monitor_origin.0 + dst.x, monitor_origin.1 + dst.y);
    (x, y, x + dst.w as i32, y + dst.h as i32) != client
}

/// The copy is shown only while the game is the foreground window (alt-tab hides it).
pub fn visible(foreground: isize, game: isize) -> bool {
    foreground == game
}

/// Counts captured (real) and presented (shown) frames, reported once a second.
pub struct FpsCounter {
    since: Instant,
    real: u32,
    shown: u32,
}

impl FpsCounter {
    pub fn new(now: Instant) -> Self {
        FpsCounter { since: now, real: 0, shown: 0 }
    }

    pub fn real(&mut self) {
        self.real += 1;
    }

    /// Frames the game delivered, including ones skipped because a newer one came first.
    pub fn add_real(&mut self, n: u32) {
        self.real += n;
    }

    pub fn shown(&mut self) {
        self.shown += 1;
    }

    pub fn take_if_due(&mut self, now: Instant) -> Option<(u32, u32)> {
        if now.duration_since(self.since) < Duration::from_secs(1) {
            return None;
        }
        let out = (self.real, self.shown);
        *self = FpsCounter::new(now);
        Some(out)
    }
}

/// Whether the process `pid` is still running.
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return false };
        let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        let _ = CloseHandle(h);
        running
    }
}

/// The helper's entry point; the return value is its exit code.
pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args().collect();
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("wgl-fg: {e}");
            return 3;
        }
    };
    let log_guard = crate::logging::init_logging_as(&args.log_dir, "wgl-fg");
    crate::logging::install_panic_hook_as(&args.log_dir, "wgl-fg-crash.log");
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    tracing::info!(hwnd = args.hwnd, sharpness = args.sharpness, generate = args.generate.as_str(), upscale = args.upscale, quality = ?args.quality, "helper started");
    #[cfg(windows)]
    let code = run::run(&args);
    #[cfg(not(windows))]
    let code = 3;
    // Not `code=`: the log redactor hides anything that looks like a sign-in code.
    tracing::info!(exit = code, "helper stopped");
    drop(log_guard); // flush before the process ends
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_args_reads_all_four_flags() {
        let a = parse_args(&s(&["wgl-fg.exe", "--hwnd", "1234", "--wgl-pid", "42", "--sharpness", "75", "--log-dir", r"C:\L [x]"])).unwrap();
        assert_eq!(a.hwnd, 1234);
        assert_eq!(a.wgl_pid, 42);
        assert_eq!(a.sharpness, 75);
        assert_eq!(a.log_dir, std::path::PathBuf::from(r"C:\L [x]"));
    }

    #[test]
    fn parse_args_reads_generate_and_defaults_it_off() {
        let base = ["wgl-fg.exe", "--hwnd", "1", "--wgl-pid", "2", "--sharpness", "3", "--log-dir", "x"];
        assert_eq!(parse_args(&s(&base)).unwrap().generate, FgMode::Off);
        assert!(parse_args(&s(&base)).unwrap().upscale);
        assert!(!parse_args(&s(&[&base[..], &["--upscale", "off"]].concat())).unwrap().upscale);
        let with = |v: &str| parse_args(&s(&[&base[..], &["--generate", v]].concat()));
        assert_eq!(with("x2").unwrap().generate, FgMode::X2);
        assert_eq!(with("x1.5").unwrap().generate, FgMode::X1_5);
        assert_eq!(with("dynamic").unwrap().generate, FgMode::Dynamic);
        assert_eq!(with("off").unwrap().generate, FgMode::Off);
        assert!(with("x9").is_err());
    }

    #[test]
    fn parse_args_reads_the_target_and_focus_and_knows_when_to_only_count() {
        let base = ["wgl-fg.exe", "--hwnd", "1", "--wgl-pid", "2", "--sharpness", "0", "--log-dir", "x", "--upscale", "off"];
        let with = |more: &[&str]| parse_args(&s(&[&base[..], more].concat())).unwrap();
        let plain = with(&[]);
        assert_eq!((plain.target, plain.quality.focus, plain.only_counts()), (0, false, true));
        let set = with(&["--generate", "x2", "--target", "120", "--focus", "on"]);
        assert_eq!((set.target, set.quality.focus, set.only_counts()), (120, true, false));
    }

    #[test]
    fn parse_args_names_the_missing_flag() {
        let e = parse_args(&s(&["wgl-fg.exe", "--wgl-pid", "42", "--sharpness", "75", "--log-dir", "x"])).unwrap_err();
        assert!(e.contains("--hwnd"), "{e}");
    }

    #[test]
    fn parse_args_rejects_sharpness_over_100() {
        assert!(parse_args(&s(&["wgl-fg.exe", "--hwnd", "1", "--wgl-pid", "2", "--sharpness", "101", "--log-dir", "x"])).is_err());
        assert!(parse_args(&s(&["wgl-fg.exe", "--hwnd", "x", "--wgl-pid", "2", "--sharpness", "1", "--log-dir", "x"])).is_err());
    }

    #[test]
    fn fit_keeps_the_aspect_and_centres() {
        assert_eq!(fit(1280, 720, 3840, 2160), Rect { x: 0, y: 0, w: 3840, h: 2160 });
        assert_eq!(fit(1024, 768, 1920, 1080), Rect { x: 240, y: 0, w: 1440, h: 1080 });
        assert_eq!(fit(1920, 1080, 1920, 1200), Rect { x: 0, y: 60, w: 1920, h: 1080 });
        assert_eq!(fit(0, 0, 1920, 1080), Rect { x: 0, y: 0, w: 0, h: 0 });
    }

    #[test]
    fn fps_counter_reports_once_a_second() {
        let t0 = Instant::now();
        let mut c = FpsCounter::new(t0);
        for _ in 0..60 {
            c.real();
        }
        for _ in 0..120 {
            c.shown();
        }
        assert_eq!(c.take_if_due(t0 + Duration::from_millis(999)), None);
        assert_eq!(c.take_if_due(t0 + Duration::from_millis(1000)), Some((60, 120)));
        c.real();
        assert_eq!(c.take_if_due(t0 + Duration::from_millis(1500)), None);
        assert_eq!(c.take_if_due(t0 + Duration::from_millis(2000)), Some((1, 0)));
    }

    #[test]
    fn fps_counter_adds_frames_that_arrived_while_busy() {
        let t0 = Instant::now();
        let mut c = FpsCounter::new(t0);
        c.add_real(3);
        c.real();
        c.shown();
        assert_eq!(c.take_if_due(t0 + Duration::from_secs(1)), Some((4, 1)));
    }

    #[test]
    fn crop_takes_the_client_area_out_of_a_windowed_frame() {
        assert_eq!(crop((100, 100, 1388, 859), (108, 131, 1388, 851)), Rect { x: 8, y: 31, w: 1280, h: 720 });
    }

    #[test]
    fn crop_of_a_borderless_window_is_the_whole_frame() {
        assert_eq!(crop((0, 0, 1920, 1080), (0, 0, 1920, 1080)), Rect { x: 0, y: 0, w: 1920, h: 1080 });
        assert_eq!(crop((0, 0, 100, 100), (50, 50, 300, 300)), Rect { x: 50, y: 50, w: 50, h: 50 }, "clamped to the frame");
    }

    #[test]
    fn takeover_only_when_the_copy_does_not_sit_exactly_over_the_game() {
        let full = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        assert!(!needs_takeover(full, (0, 0), (0, 0, 1920, 1080)), "borderless at screen size");
        assert!(!needs_takeover(Rect { x: 0, y: 0, w: 2560, h: 1440 }, (1920, 0), (1920, 0, 4480, 1440)), "on a second monitor");
        assert!(needs_takeover(Rect { x: 0, y: 60, w: 1920, h: 1080 }, (0, 0), (0, 0, 1920, 1080)), "same size, centred elsewhere");
        assert!(needs_takeover(Rect { x: 0, y: 0, w: 3840, h: 2160 }, (0, 0), (100, 100, 1380, 820)), "scaled up");
    }

    #[test]
    fn visible_only_while_the_game_is_foreground() {
        assert!(visible(5, 5));
        assert!(!visible(6, 5));
        assert!(!visible(0, 5));
    }

    #[cfg(windows)]
    #[test]
    fn pid_alive_is_true_for_us_and_false_for_a_dead_pid() {
        assert!(pid_alive(std::process::id()));
        let mut child = std::process::Command::new("cmd").args(["/c", "exit", "0"]).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        assert!(!pid_alive(pid));
    }
}
