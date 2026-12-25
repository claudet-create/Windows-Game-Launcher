//! WGL's side of upscaling and frame generation: which games use it, and running the helper.

pub mod protocol;
pub mod window;

use crate::db::game_prefs::{FgChoice, GameFramegen};
use crate::fg::interp::Quality;
use crate::db::settings::{FgMode, FramegenSettings};

/// Frame Modifications are out of WGL for now, whatever was chosen before. The choices stay saved.
pub const OFFERED: bool = false;

/// What the helper is started with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperOpts {
    pub quality: Quality,
    /// Fill the screen; otherwise the picture stays over the game, at the game's size.
    pub upscale: bool,
    pub sharpness: u32,
    pub generation: FgMode,
    /// Frames per second to aim for with generated frames (0: as many as the screen shows).
    pub target: u32,
}

/// Leaves the picture alone and only counts the game's frames, for the performance panel.
pub const COUNT: HelperOpts = HelperOpts { quality: Quality { occlusion: false, adaptive: false, text_guard: false, focus: false }, upscale: false, sharpness: 0, generation: FgMode::Off, target: 0 };

/// Whether NVIDIA's frame generation should run for a game instead of WGL's. The light modes are only WGL's.
pub fn wants_nvidia(defaults: &FramegenSettings, game: GameFramegen) -> bool {
    defaults.nvidia && !matches!(game.generation.unwrap_or(defaults.generation), FgMode::Off | FgMode::Fidelity | FgMode::Hitch)
}

/// The helper options for a game, or `None` when it uses neither upscaling nor frame generation.
/// `nvidia`: NVIDIA makes the frames for it.
pub fn effective(defaults: &FramegenSettings, game: GameFramegen, nvidia: bool) -> Option<HelperOpts> {
    let upscale = match game.upscaling {
        FgChoice::Off => false,
        FgChoice::On => true,
        FgChoice::Default => defaults.upscaling,
    };
    let generation = if nvidia { FgMode::Off } else { game.generation.unwrap_or(defaults.generation) };
    let sharpness = if upscale { defaults.sharpness.min(100) } else { 0 };
    (upscale || generation != FgMode::Off).then_some(HelperOpts { quality: Quality { occlusion: defaults.occlusion, adaptive: defaults.adaptive, text_guard: defaults.text_guard, focus: game.focus }, upscale, sharpness, generation, target: game.target.unwrap_or(0) })
}

/// Whether this Windows can capture a game window without a yellow border (Windows 11, or a
/// recent Windows 10).
#[cfg(windows)]
pub fn supported() -> bool {
    use windows::core::h;
    use windows::Foundation::Metadata::ApiInformation;
    use windows::Graphics::Capture::GraphicsCaptureSession;
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
        && ApiInformation::IsPropertyPresent(h!("Windows.Graphics.Capture.GraphicsCaptureSession"), h!("IsBorderRequired")).unwrap_or(false)
}

#[cfg(not(windows))]
pub fn supported() -> bool {
    false
}

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::store::GameKey;
use protocol::{parse_line, FgFps, Line};

/// How the supervisor waits.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often to look for the game window.
    pub poll: Duration,
    /// How long to look before giving up.
    pub window_wait: Duration,
    /// A helper that ends sooner than this counts towards giving up (3 in a row).
    pub quick_exit: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing { poll: Duration::from_secs(1), window_wait: Duration::from_secs(60), quick_exit: Duration::from_secs(5) }
    }
}

/// Starts the helper for a window; its stdout must be piped.
pub type Spawn = Arc<dyn Fn(isize, &HelperOpts) -> std::io::Result<Child> + Send + Sync>;

/// Finds the game window, if it's there yet.
pub type Find = Box<dyn Fn() -> Option<isize> + Send>;

struct Supervised {
    counts: bool,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

/// Runs one helper per game that uses WGL Upscaling, restarts it when the game window changes,
/// and stops it with the game. Nothing here can end the game: the helper isn't in its job.
pub struct FramegenManager {
    spawn: Spawn,
    timing: Timing,
    on_ready: Arc<dyn Fn() + Send + Sync>,
    games: Mutex<HashMap<GameKey, Supervised>>,
    stats: Arc<Mutex<HashMap<GameKey, FgFps>>>,
}

impl FramegenManager {
    pub fn new(spawn: Spawn, timing: Timing, on_ready: Arc<dyn Fn() + Send + Sync>) -> Self {
        FramegenManager { spawn, timing, on_ready, games: Mutex::new(HashMap::new()), stats: Arc::new(Mutex::new(HashMap::new())) }
    }

    pub fn start(&self, game: GameKey, opts: HelperOpts, find: Find) {
        self.stop(&game);
        let s = Supervised { counts: opts == COUNT, stop: Arc::new(AtomicBool::new(false)), done: Arc::new(AtomicBool::new(false)), child: Arc::new(Mutex::new(None)) };
        let ctx = Ctx {
            game: game.clone(),
            opts,
            find,
            spawn: self.spawn.clone(),
            timing: self.timing,
            on_ready: self.on_ready.clone(),
            stats: self.stats.clone(),
            stop: s.stop.clone(),
            child: s.child.clone(),
        };
        let done = s.done.clone();
        self.games.lock().unwrap().insert(game, s);
        let spawned = std::thread::Builder::new().name("framegen".into()).spawn(move || {
            ctx.supervise();
            done.store(true, Ordering::SeqCst);
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "couldn't start WGL Upscaling");
        }
    }

    pub fn stop(&self, game: &GameKey) {
        let Some(s) = self.games.lock().unwrap().remove(game) else { return };
        s.stop.store(true, Ordering::SeqCst);
        if let Some(c) = s.child.lock().unwrap().as_mut() {
            let _ = c.kill();
        }
    }

    /// Whether a game's supervisor is still looking for its window or running its helper.
    pub fn supervising(&self, game: &GameKey) -> bool {
        self.games.lock().unwrap().get(game).is_some_and(|s| !s.done.load(Ordering::SeqCst))
    }

    /// Whether a game's helper only counts frames.
    pub fn only_counts(&self, game: &GameKey) -> bool {
        self.games.lock().unwrap().get(game).is_some_and(|s| s.counts)
    }

    /// The latest frame rates from a running helper, and the game they are from.
    pub fn stats(&self) -> Option<(GameKey, FgFps)> {
        self.stats.lock().unwrap().iter().next().map(|(game, fps)| (game.clone(), *fps))
    }
}

struct Ctx {
    game: GameKey,
    opts: HelperOpts,
    find: Find,
    spawn: Spawn,
    timing: Timing,
    on_ready: Arc<dyn Fn() + Send + Sync>,
    stats: Arc<Mutex<HashMap<GameKey, FgFps>>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Ctx {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn wait_for_window(&self) -> Option<isize> {
        let start = Instant::now();
        loop {
            if self.stopped() {
                return None;
            }
            if let Some(h) = (self.find)() {
                return Some(h);
            }
            if start.elapsed() >= self.timing.window_wait {
                return None;
            }
            std::thread::sleep(self.timing.poll);
        }
    }

    fn supervise(&self) {
        let game = &self.game;
        // Crashes (any exit but "window gone"): 3 quick ones in a row, or 5 in all, and it stops.
        let (mut quick, mut crashes) = (0, 0);
        loop {
            let Some(hwnd) = self.wait_for_window() else {
                if !self.stopped() {
                    tracing::info!(game = %game, "no game window found for WGL Upscaling");
                }
                return;
            };
            let started = Instant::now();
            let mut child = match (self.spawn)(hwnd, &self.opts) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(game = %game, error = %e, "couldn't start the upscaling helper");
                    return;
                }
            };
            tracing::info!(game = %game, "upscaling helper started");
            let out = child.stdout.take();
            *self.child.lock().unwrap() = Some(child);
            if self.stopped() {
                // Stopped between spawning and storing the child.
                if let Some(c) = self.child.lock().unwrap().as_mut() {
                    let _ = c.kill();
                }
            }
            if let Some(out) = out {
                for line in BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    match parse_line(&line) {
                        // The copy was put on top: lift the performance overlay above it again.
                        Some(Line::Ready | Line::Shown) => (self.on_ready)(),
                        Some(Line::Fps(f)) => {
                            self.stats.lock().unwrap().insert(game.clone(), f);
                        }
                        None => {}
                    }
                }
            }
            let status = self.child.lock().unwrap().take().map(|mut c| c.wait());
            self.stats.lock().unwrap().remove(game);
            if self.stopped() {
                return;
            }
            let exit = status.and_then(Result::ok).and_then(|s| s.code());
            // Not `code=`: the log redactor hides anything that looks like a sign-in code.
            tracing::info!(game = %game, exit, "upscaling helper ended");
            if exit == Some(protocol::EXIT_WINDOW_GONE) {
                continue; // the game recreated its window: find the new one
            }
            crashes += 1;
            quick = if started.elapsed() < self.timing.quick_exit { quick + 1 } else { 0 };
            if quick >= 3 || crashes >= 5 {
                tracing::warn!(game = %game, "the upscaling helper keeps stopping; giving up until the game starts again");
                return;
            }
        }
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// Starts the real `wgl-fg.exe` (next to `wgl.exe`) for a window, logging to `log_dir`.
#[cfg(windows)]
pub fn helper_spawner(log_dir: std::path::PathBuf) -> Spawn {
    Arc::new(move |hwnd, opts| {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = std::env::current_exe()?.with_file_name("wgl-fg.exe");
        Command::new(exe)
            .args(["--hwnd", &hwnd.to_string(), "--wgl-pid", &std::process::id().to_string(), "--sharpness", &opts.sharpness.to_string(), "--generate", opts.generation.as_str(), "--occlusion", on_off(opts.quality.occlusion), "--adaptive", on_off(opts.quality.adaptive), "--text-guard", on_off(opts.quality.text_guard), "--focus", on_off(opts.quality.focus), "--target", &opts.target.to_string(), "--upscale", on_off(opts.upscale), "--log-dir"])
            .arg(&log_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::game_prefs::{FgChoice, GameFramegen};
    use crate::db::settings::{FgMode, FramegenSettings};

    const TAB: FramegenSettings = FramegenSettings { upscaling: true, sharpness: 40, generation: FgMode::X2, nvidia: true, occlusion: true, adaptive: false, text_guard: true, out_of_view: false };

    fn opts(defaults: &FramegenSettings, upscaling: FgChoice, generation: Option<FgMode>) -> Option<(bool, u32, FgMode)> {
        effective(defaults, GameFramegen { upscaling, generation, ..Default::default() }, false).map(|o| (o.upscale, o.sharpness, o.generation))
    }

    #[test]
    fn a_game_follows_the_tab_unless_it_chooses_its_own() {
        use FgChoice::{Default, Off, On};
        assert_eq!(opts(&TAB, Default, None), Some((true, 40, FgMode::X2)));
        assert_eq!(opts(&TAB, Default, Some(FgMode::X4)), Some((true, 40, FgMode::X4)));
        let off = FramegenSettings { upscaling: false, generation: FgMode::Off, ..TAB };
        assert_eq!(opts(&off, Default, None), None);
        assert_eq!(opts(&off, On, None), Some((true, 40, FgMode::Off)));
        assert_eq!(opts(&TAB, Off, Some(FgMode::Off)), None);
        assert_eq!(opts(&FramegenSettings { sharpness: 250, ..TAB }, Default, None).unwrap().1, 100);
    }

    #[test]
    fn upscaling_and_frame_generation_work_without_each_other() {
        assert_eq!(effective(&TAB, GameFramegen::default(), false).unwrap().quality, Quality { occlusion: true, adaptive: false, text_guard: true, focus: false });
        let own = effective(&TAB, GameFramegen { focus: true, target: Some(120), ..Default::default() }, false).unwrap();
        assert_eq!((own.quality.focus, own.target), (true, 120));
        assert_eq!(opts(&TAB, FgChoice::Off, None), Some((false, 0, FgMode::X2)), "no enlarging or sharpening");
        assert_eq!(opts(&TAB, FgChoice::Default, Some(FgMode::Off)), Some((true, 40, FgMode::Off)));
    }

    #[test]
    fn nvidia_takes_over_full_frame_generation_only() {
        let game = |generation| GameFramegen { generation, ..Default::default() };
        for (own, takes) in [(None, true), (Some(FgMode::X3), true), (Some(FgMode::Dynamic), true), (Some(FgMode::Off), false), (Some(FgMode::Fidelity), false), (Some(FgMode::Hitch), false)] {
            assert_eq!(wants_nvidia(&TAB, game(own)), takes, "{own:?}");
        }
        assert!(!wants_nvidia(&FramegenSettings { nvidia: false, ..TAB }, game(None)));
        assert_eq!(effective(&TAB, game(None), true).unwrap().generation, FgMode::Off, "upscaling stays");
        assert_eq!(effective(&FramegenSettings { upscaling: false, ..TAB }, game(None), true), None);
    }

    #[cfg(windows)]
    #[test]
    fn framegen_is_supported_on_this_pc() {
        assert!(supported(), "this PC runs Windows 11");
    }

    #[cfg(windows)]
    mod supervisor {
        use super::super::*;
        use crate::store::{GameKey, StoreId};
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        fn game() -> GameKey {
            GameKey { store: StoreId::Gog, id: "1".into() }
        }

        fn timing() -> Timing {
            Timing { poll: Duration::from_millis(20), window_wait: Duration::from_millis(300), quick_exit: Duration::from_millis(200) }
        }

        /// Spawns `program args` for every start, recording the window and the process id.
        struct Rig {
            mgr: FramegenManager,
            hwnds: Arc<Mutex<Vec<isize>>>,
            pids: Arc<Mutex<Vec<u32>>>,
            ready: Arc<AtomicUsize>,
        }

        fn rig(program: &'static str, args: &'static [&'static str]) -> Rig {
            rig_with(program, args, timing())
        }

        fn rig_with(program: &'static str, args: &'static [&'static str], timing: Timing) -> Rig {
            let (hwnds, pids, ready) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
            let (h2, p2, r2) = (hwnds.clone(), pids.clone(), ready.clone());
            let spawn: Spawn = Arc::new(move |hwnd, _opts| {
                h2.lock().unwrap().push(hwnd);
                let child = Command::new(program).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).stdin(Stdio::null()).spawn()?;
                p2.lock().unwrap().push(child.id());
                Ok(child)
            });
            let mgr = FramegenManager::new(spawn, timing, Arc::new(move || {
                r2.fetch_add(1, Ordering::SeqCst);
            }));
            Rig { mgr, hwnds, pids, ready }
        }

        fn until(mut f: impl FnMut() -> bool, max: Duration) -> bool {
            let start = Instant::now();
            while start.elapsed() < max {
                if f() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            f()
        }

        const OPTS: HelperOpts = HelperOpts { quality: Quality { occlusion: true, adaptive: true, text_guard: true, focus: false }, upscale: true, sharpness: 50, generation: crate::db::settings::FgMode::Off, target: 0 };

        #[test]
        fn spawns_once_the_window_appears() {
            let r = rig("cmd", &["/c", "exit", "0"]);
            let calls = Arc::new(AtomicUsize::new(0));
            let c2 = calls.clone();
            r.mgr.start(game(), OPTS, Box::new(move || if c2.fetch_add(1, Ordering::SeqCst) < 2 { None } else { Some(7) }));
            assert!(until(|| !r.hwnds.lock().unwrap().is_empty(), Duration::from_secs(2)));
            assert_eq!(r.hwnds.lock().unwrap()[0], 7);
            r.mgr.stop(&game());
        }

        #[test]
        fn gives_up_when_no_window_appears() {
            let r = rig("cmd", &["/c", "exit", "0"]);
            r.mgr.start(game(), OPTS, Box::new(|| None));
            assert!(until(|| !r.mgr.supervising(&game()), Duration::from_millis(500)), "still looking after window_wait");
            assert!(r.hwnds.lock().unwrap().is_empty());
        }

        #[test]
        fn restarts_the_helper_when_it_exits_while_the_game_runs() {
            let r = rig("cmd", &["/c", "ping -n 2 127.0.0.1 >nul & exit 2"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| r.hwnds.lock().unwrap().len() >= 2, Duration::from_secs(4)), "not restarted");
            r.mgr.stop(&game());
        }

        #[test]
        fn gives_up_after_three_quick_exits() {
            let r = rig("cmd", &["/c", "exit", "1"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| !r.mgr.supervising(&game()), Duration::from_secs(3)), "never gave up");
            assert_eq!(r.hwnds.lock().unwrap().len(), 3);
        }

        #[test]
        fn window_changes_are_not_crashes() {
            // Exit 2 = the game window went away (it recreated it): find it again, however often.
            let r = rig("cmd", &["/c", "exit", "2"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| r.hwnds.lock().unwrap().len() > 4, Duration::from_secs(4)), "gave up on window changes");
            r.mgr.stop(&game());
        }

        #[test]
        fn gives_up_after_five_crashes_even_slow_ones() {
            let t = Timing { quick_exit: Duration::ZERO, ..timing() };
            let r = rig_with("cmd", &["/c", "exit", "1"], t);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| !r.mgr.supervising(&game()), Duration::from_secs(4)), "restarts forever");
            assert_eq!(r.hwnds.lock().unwrap().len(), 5);
        }

        #[test]
        fn raises_the_overlay_each_time_the_copy_comes_back() {
            let r = rig("cmd", &["/c", "echo ready& echo shown& echo shown& ping -n 2 127.0.0.1 >nul"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| r.ready.load(Ordering::SeqCst) == 3, Duration::from_secs(2)), "raised {} times", r.ready.load(Ordering::SeqCst));
            r.mgr.stop(&game());
        }

        #[test]
        fn stop_kills_a_running_helper() {
            let r = rig("ping", &["-n", "30", "127.0.0.1"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| !r.pids.lock().unwrap().is_empty(), Duration::from_secs(2)));
            let pid = r.pids.lock().unwrap()[0];
            assert!(crate::fg::pid_alive(pid));
            r.mgr.stop(&game());
            assert!(until(|| !crate::fg::pid_alive(pid), Duration::from_secs(1)), "helper still running after stop");
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(r.hwnds.lock().unwrap().len(), 1, "respawned after stop");
        }

        #[test]
        fn reads_stats_and_ready_from_stdout() {
            let r = rig("cmd", &["/c", "echo ready& echo fps 60 120& ping -n 3 127.0.0.1 >nul"]);
            r.mgr.start(game(), OPTS, Box::new(|| Some(5)));
            assert!(until(|| r.mgr.stats() == Some((game(), FgFps { real: 60, shown: 120, mode: None })), Duration::from_secs(2)), "{:?}", r.mgr.stats());
            assert_eq!(r.ready.load(Ordering::SeqCst), 1);
            r.mgr.stop(&game());
            assert!(until(|| r.mgr.stats().is_none(), Duration::from_secs(3)), "stats kept after the helper ended");
        }
    }
}
