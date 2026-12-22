//! The helper's main loop: capture the game, draw it full-screen, report, and quit on its own when
//! WGL or the game window is gone.

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Magnification::{MagInitialize, MagShowSystemCursor, MagUninitialize};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::capture::Capture;
use super::gpu::{Gpu, Scaler};
use super::history::History;
use super::interp::Interpolator;
use super::output::Output;
use super::pace::{Aside, Chooser, Pacer};
use super::{crop, fit, needs_takeover, pid_alive, visible, Args, FpsCounter, Rect};
use crate::db::settings::FgMode;
use crate::framegen::protocol::{stats_line, FgFps};

/// Exit codes WGL acts on.
pub const EXIT_WGL_GONE: i32 = 0;
pub use crate::framegen::protocol::EXIT_WINDOW_GONE;
pub const EXIT_CANT_START: i32 = 3;

type Ltrb = (i32, i32, i32, i32);

fn frame_bounds(h: HWND) -> Option<Ltrb> {
    let mut r = RECT::default();
    unsafe { DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32) }.ok()?;
    Some((r.left, r.top, r.right, r.bottom))
}

fn client_screen(h: HWND) -> Option<Ltrb> {
    let mut r = RECT::default();
    let mut p = POINT::default();
    unsafe {
        GetClientRect(h, &mut r).ok()?;
        if !ClientToScreen(h, &mut p).as_bool() {
            return None;
        }
    }
    Some((p.x, p.y, p.x + r.right, p.y + r.bottom))
}

fn monitor_rect(h: HWND) -> Ltrb {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(m, &mut mi);
    }
    let r = mi.rcMonitor;
    (r.left, r.top, r.right, r.bottom)
}

/// The refresh rate of the monitor the window is on (0 if Windows won't say).
fn refresh_hz(h: HWND) -> u32 {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFOEXW};
    unsafe {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            return 0;
        }
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() { dm.dmDisplayFrequency } else { 0 }
    }
}

/// Where the loop's time goes, logged every few seconds (to find what limits the frame rate).
#[derive(Default)]
struct LoopTimes {
    loops: u32,
    arrived: u32,
    drawn: u32,
    generated: u32,
    wait: Duration,
    draw: Duration,
    present: Duration,
}

impl LoopTimes {
    fn log_and_reset(&mut self, secs: f32, mode: FgMode, gpu: &GpuLoad) {
        let ms = |d: Duration, n: u32| if n == 0 { 0.0 } else { d.as_secs_f32() * 1000.0 / n as f32 };
        tracing::info!(
            mode = mode.as_str(),
            arrived_per_s = (self.arrived as f32 / secs).round(),
            drawn_per_s = (self.drawn as f32 / secs).round(),
            generated_per_s = (self.generated as f32 / secs).round(),
            loops_per_s = (self.loops as f32 / secs).round(),
            wait_ms = format!("{:.2}", ms(self.wait, self.loops)),
            draw_ms = format!("{:.2}", ms(self.draw, self.drawn)),
            present_ms = format!("{:.2}", ms(self.present, self.drawn)),
            gpu_busy = gpu.busy.load(Ordering::Relaxed),
            gpu_memory = gpu.memory.load(Ordering::Relaxed),
            "timing"
        );
        *self = LoopTimes::default();
    }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// While the picture is scaled, the real pointer would be in the wrong place: it is hidden and
/// kept inside the game window, and the captured pointer is drawn (scaled) instead. Undone on drop.
#[derive(Default)]
struct CursorTakeover {
    hidden: bool,
    clipped: bool,
}

impl CursorTakeover {
    fn engage(&mut self, clip: Ltrb) {
        unsafe {
            if !self.hidden && MagInitialize().as_bool() {
                let _ = MagShowSystemCursor(false);
                self.hidden = true;
            }
            let r = RECT { left: clip.0, top: clip.1, right: clip.2, bottom: clip.3 };
            self.clipped = ClipCursor(Some(&r)).is_ok();
        }
    }

    fn release(&mut self) {
        unsafe {
            if self.clipped {
                let _ = ClipCursor(None);
                self.clipped = false;
            }
            if self.hidden {
                let _ = MagShowSystemCursor(true);
                let _ = MagUninitialize();
                self.hidden = false;
            }
        }
    }
}

impl Drop for CursorTakeover {
    fn drop(&mut self) {
        self.release();
    }
}

/// The graphics card, kept up to date in the background (0 while unknown).
#[derive(Default)]
struct GpuLoad {
    /// How busy the busiest card is, in percent.
    busy: AtomicU32,
    /// How full its memory is, in percent. A full one makes everything stutter, whatever else is done.
    memory: AtomicU32,
}

fn watch_gpu_load() -> Arc<GpuLoad> {
    let load = Arc::new(GpuLoad::default());
    let out = load.clone();
    let _ = std::thread::Builder::new().name("gpu-load".into()).spawn(move || {
        let monitor = crate::perf::PerfMonitor::new();
        loop {
            let gpu = monitor.snapshot().gpu.unwrap_or_default();
            out.busy.store(gpu.busiest.unwrap_or(0.0) as u32, Ordering::Relaxed);
            out.memory.store((gpu.vram_used.unwrap_or(0) * 100 / gpu.vram_total.max(1)) as u32, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    load
}

fn say(line: &str) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Only reports how many frames a second the game shows (at most as many as the screen).
fn count(args: &Args, game: HWND) -> i32 {
    let mut capture = match Gpu::hardware().map_err(|e| e.to_string()).and_then(|gpu| Capture::new(&gpu, args.hwnd)) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "couldn't start counting the game's frames");
            return EXIT_CANT_START;
        }
    };
    let mut fps = FpsCounter::new(Instant::now());
    loop {
        pump();
        if let Some((real, _)) = fps.take_if_due(Instant::now()) {
            say(&stats_line(FgFps { real, shown: real, mode: None }));
        }
        if !pid_alive(args.wgl_pid) {
            return EXIT_WGL_GONE;
        }
        if !unsafe { IsWindow(Some(game)) }.as_bool() {
            return EXIT_WINDOW_GONE;
        }
        drop(capture.next_frame(Duration::from_millis(100)));
        fps.add_real(capture.take_arrived());
    }
}

pub fn run(args: &Args) -> i32 {
    let game = HWND(args.hwnd as *mut _);
    if !unsafe { IsWindow(Some(game)) }.as_bool() {
        tracing::warn!("the game window doesn't exist");
        return EXIT_WINDOW_GONE;
    }
    if args.only_counts() {
        return count(args, game);
    }
    // Upscaling fills the screen; without it the picture lies exactly over the game.
    // shortcut: the monitor is picked once; moving the game to another screen needs a restart.
    let mut area = if args.upscale { monitor_rect(game) } else { client_screen(game).unwrap_or_default() };
    let started = (|| -> Result<(Gpu, Scaler, Option<Interpolator>, Capture, Output), String> {
        let gpu = Gpu::hardware().map_err(|e| e.to_string())?;
        let scaler = Scaler::new(&gpu)?;
        let interpolator = (args.generate != FgMode::Off).then(|| Interpolator::new(&gpu, args.quality)).transpose()?;
        let capture = Capture::new(&gpu, args.hwnd)?;
        let output = Output::new(&gpu, area)?;
        Ok((gpu, scaler, interpolator, capture, output))
    })();
    let (gpu, mut scaler, mut interpolator, mut capture, mut output) = match started {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "couldn't start capturing the game");
            return EXIT_CANT_START;
        }
    };
    let mut hz = refresh_hz(game);
    tracing::info!(width = output.w, height = output.h, refresh_hz = hz, "output ready");
    let mut cursor = CursorTakeover::default();
    let mut fps = FpsCounter::new(Instant::now());
    let (mut showing, mut ready) = (false, false);
    let (mut history, mut pacer, mut chooser) = (History::default(), Pacer::default(), Chooser::aiming(args.generate, hz, args.target));
    // How long the card needs before the first picture of a set is ready. All of them wait that much
    // longer, so the first isn't late and bunched up with the second.
    let mut head_start = Duration::ZERO;
    let gpu_load = watch_gpu_load();
    let mut aside = Aside::default();
    // Without anything else to do, the copy is hidden as well, and the game has the card to itself.
    let only_generates = args.generate != FgMode::Off && !args.upscale && args.sharpness == 0;
    let (mut times, mut times_since) = (LoopTimes::default(), Instant::now());
    loop {
        pump();
        let in_front = visible(unsafe { GetForegroundWindow() }.0 as isize, args.hwnd);
        if times_since.elapsed() >= Duration::from_secs(5) {
            let mode = if aside.on() { FgMode::Off } else { chooser.running() };
            times.log_and_reset(times_since.elapsed().as_secs_f32(), mode, &gpu_load);
            times_since = Instant::now();
        }
        if let Some((real, shown)) = fps.take_if_due(Instant::now()) {
            if interpolator.is_some() && in_front && aside.second(real) {
                tracing::info!(aside = aside.on(), game_fps = real, gpu_busy = gpu_load.busy.load(Ordering::Relaxed), gpu_memory = gpu_load.memory.load(Ordering::Relaxed), "stepping aside or coming back");
                history = History::default();
                interpolator.iter_mut().for_each(Interpolator::release);
            }
            let mode = (args.generate != FgMode::Off).then(|| if aside.on() { FgMode::Off } else { chooser.running() });
            let shown = if aside.on() && only_generates { real } else { shown };
            say(&stats_line(FgFps { real, shown, mode }));
        }
        if !pid_alive(args.wgl_pid) {
            tracing::info!("WGL has closed; stopping");
            return EXIT_WGL_GONE;
        }
        if !unsafe { IsWindow(Some(game)) }.as_bool() {
            tracing::info!("the game window has closed");
            return EXIT_WINDOW_GONE;
        }
        let want = in_front && !(aside.on() && only_generates);
        if want != showing {
            showing = want;
            output.show(want);
            if want && ready {
                say("shown"); // the copy went on top again: WGL lifts its overlay above it
            }
            if !want {
                cursor.release();
                capture.set_cursor(false);
            }
        }
        if let Some(client) = client_screen(game).filter(|c| showing && !args.upscale && *c != area && c.2 > c.0 && c.3 > c.1) {
            // The game's window moved or changed size: follow it.
            if (client.2 - client.0, client.3 - client.1) == (area.2 - area.0, area.3 - area.1) {
                output.move_to(client.0, client.1);
            } else {
                match Output::new(&gpu, client) {
                    Ok(o) => output = o,
                    Err(e) => {
                        tracing::error!(error = %e, "couldn't follow the game's new size");
                        return EXIT_CANT_START;
                    }
                }
                output.show(true);
                say("shown");
            }
            area = client;
            let now = refresh_hz(game); // it may be on another screen now
            if now != hz {
                hz = now;
                chooser = Chooser::aiming(args.generate, hz, args.target);
            }
        }
        let waited = Instant::now();
        let next = capture.next_frame(Duration::from_millis(if showing { 50 } else { 100 }));
        times.loops += 1;
        times.wait += waited.elapsed();
        let delivered = capture.take_arrived();
        fps.add_real(delivered);
        times.arrived += delivered;
        let Some(frame) = next else { continue };
        if !showing {
            continue;
        }
        let (Some(fb), Some(client)) = (frame_bounds(game), client_screen(game)) else { continue };
        let mut src = crop(fb, client);
        src.w = src.w.min(frame.w.saturating_sub(src.x.max(0) as u32));
        src.h = src.h.min(frame.h.saturating_sub(src.y.max(0) as u32));
        if src.w == 0 || src.h == 0 {
            continue; // between window sizes: nothing to show yet
        }
        let dst = fit(src.w, src.h, output.w, output.h);
        let takeover = args.upscale && needs_takeover(dst, (area.0, area.1), client);
        capture.set_cursor(takeover);
        if takeover {
            cursor.engage(client);
        } else {
            cursor.release();
        }
        let mut generated = 0;
        let arrived = Instant::now();
        // Draws a picture, then puts it on screen at `when` (plus the head start, for pictures of a set
        // with this much time between them) unless the user has switched away by then
        // (the next pass hides the copy).
        let mut show = |picture: &ID3D11Texture2D, area: Rect, when: Instant, apart: Option<Duration>| -> Result<bool, String> {
            let drawing = Instant::now();
            scaler.draw(&gpu, picture, area, output.canvas(), dst, args.sharpness)?;
            unsafe { gpu.context.Flush() }; // the card works on it while we wait
            times.draw += drawing.elapsed();
            let when = match apart.map(|a| a.mul_f32(0.6)) {
                None => when,
                Some(most) => {
                    if when == arrived {
                        gpu.finish(); // or 50 ms, which counts as well: a full card needs the head start most
                        head_start = head_start.mul_f32(0.9) + arrived.elapsed().min(most).mul_f32(0.1);
                    }
                    when + head_start.min(most)
                }
            };
            std::thread::sleep(when.saturating_duration_since(Instant::now()));
            if !visible(unsafe { GetForegroundWindow() }.0 as isize, args.hwnd) {
                return Ok(false);
            }
            let presenting = Instant::now();
            output.present(&gpu)?;
            times.present += presenting.elapsed();
            times.drawn += 1;
            fps.shown();
            Ok(true)
        };
        let interval = pacer.on_real(arrived, delivered);
        chooser.gap = pacer.gap;
        let moments = chooser.choose(arrived, interval, gpu_load.busy.load(Ordering::Relaxed));
        let drawn = (|| -> Result<(), String> {
            let Some(interpolator) = interpolator.as_mut().filter(|_| !aside.on()) else { return show(&frame.texture, src, arrived, None).map(drop) };
            history.push(&gpu, &frame.texture, src, (frame.w, frame.h))?;
            let (Some(interval), Some((a, b)), false) = (interval, history.pair(), moments.is_empty()) else {
                return show(&frame.texture, src, arrived, None).map(drop);
            };
            if moments.iter().any(|t| *t < 1.0) {
                interpolator.prepare(&gpu, a, b)?;
            }
            unsafe { gpu.context.Flush() };
            drop(frame); // copied: capture can reuse it while we wait
            let whole = Rect { x: 0, y: 0, ..src };
            let apart = Some(interval.mul_f32(chooser.lead()));
            for &t in moments {
                let when = arrived + chooser.after(t, interval);
                let on_screen = if t < 1.0 { show(&interpolator.at(&gpu, a, b, t)?, whole, when, apart)? } else { show(b, whole, when, apart)? };
                if !on_screen {
                    break;
                }
                generated += (t < 1.0) as u32;
            }
            Ok(())
        })();
        times.generated += generated;
        if let Err(e) = drawn {
            tracing::error!(error = %e, "drawing failed");
            return EXIT_CANT_START;
        }
        if !ready {
            ready = true;
            tracing::info!(src_w = src.w, src_h = src.h, dst_w = dst.w, dst_h = dst.h, "showing the game");
            say("ready");
        }
    }
}
