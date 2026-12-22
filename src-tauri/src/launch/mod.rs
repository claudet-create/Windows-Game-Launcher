pub mod process;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::display::{DisplayControl, Resolution};
use crate::library::LibraryService;
use crate::store::{GameKey, StoreResolver, NO_OWNER};
use crate::install::paths::is_within;
use process::{JobProcess, Processes};

/// The resolution chosen for a game, if any.
pub type ResolutionFor = Arc<dyn Fn(&GameKey) -> Option<Resolution> + Send + Sync>;

pub trait LaunchEvents: Send + Sync {
    fn running_changed(&self, game: &GameKey, running: bool);
    /// The game ended by itself (not through Stop) after running this long.
    fn ended(&self, _game: &GameKey, _ran: Duration) {}
    /// Just before the game's program starts. May take a moment: it isn't called on the UI's thread.
    fn starting(&self, _game: &GameKey, _exe: &Path, _folder: &Path) {}
}

struct Inner {
    resolve: StoreResolver,
    library: Arc<LibraryService>,
    events: Arc<dyn LaunchEvents>,
    poll: Duration,
    hidden: bool,
    running: Mutex<HashMap<GameKey, Arc<JobProcess>>>,
    /// Running games WGL has no job for (started without WGL, or restarted by themselves), with
    /// their processes.
    found: Mutex<HashMap<GameKey, Vec<u32>>>,
    /// Whether each running game was last put in efficiency mode, and which processes that covered.
    eased: Mutex<HashMap<GameKey, (bool, Vec<u32>)>>,
    /// Games between pressing Play and their process starting (blocks a double click).
    starting: Mutex<HashSet<GameKey>>,
    display: Mutex<Option<(Arc<dyn DisplayControl>, ResolutionFor)>>,
    /// Running games that switched the screen; it goes back once none is left.
    switched: Mutex<HashSet<GameKey>>,
}

impl Inner {
    /// Switches the screen to the game's chosen resolution, if it has one. A failure is logged and
    /// the game starts anyway.
    fn switch_display(&self, game: &GameKey) {
        let Some((display, resolution_for)) = self.display.lock().unwrap().clone() else { return };
        let Some(res) = resolution_for(game) else { return };
        match display.apply(res) {
            Ok(()) => {
                tracing::info!(game = %game, resolution = %res, "switched the screen for the game");
                self.switched.lock().unwrap().insert(game.clone());
            }
            Err(e) => tracing::warn!(game = %game, error = %e, "couldn't switch the screen resolution"),
        }
    }

    /// Puts the screen back when the last game that switched it is gone.
    fn release_display(&self, game: &GameKey) {
        let mut switched = self.switched.lock().unwrap();
        if switched.remove(game) && switched.is_empty() {
            drop(switched);
            if let Some((display, _)) = self.display.lock().unwrap().clone() {
                display.restore();
                tracing::info!("put the screen resolution back");
            }
        }
    }
}

/// Starts games, notices when they exit, and stops them. Running state lives in memory only.
#[derive(Clone)]
pub struct LaunchManager {
    inner: Arc<Inner>,
}

impl LaunchManager {
    /// `hidden` starts processes without a console window (tests).
    /// `resolve` picks the account to launch as (the installing account preferred).
    pub fn new(
        resolve: StoreResolver,
        library: Arc<LibraryService>,
        events: Arc<dyn LaunchEvents>,
        poll: Duration,
        hidden: bool,
    ) -> Self {
        LaunchManager {
            inner: Arc::new(Inner {
                resolve,
                library,
                events,
                poll,
                hidden,
                running: Mutex::new(HashMap::new()),
                found: Mutex::new(HashMap::new()),
                eased: Mutex::new(HashMap::new()),
                starting: Mutex::new(HashSet::new()),
                display: Mutex::new(None),
                switched: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Lets games start at their chosen resolution (see `display`).
    pub fn set_display(&self, display: Arc<dyn DisplayControl>, resolution_for: ResolutionFor) {
        *self.inner.display.lock().unwrap() = Some((display, resolution_for));
    }

    pub fn is_running(&self, game: &GameKey) -> bool {
        self.inner.running.lock().unwrap().contains_key(game) || self.inner.found.lock().unwrap().contains_key(game)
    }

    pub fn running(&self) -> Vec<GameKey> {
        let mut all: HashSet<GameKey> = self.inner.running.lock().unwrap().keys().cloned().collect();
        all.extend(self.inner.found.lock().unwrap().keys().cloned());
        all.into_iter().collect()
    }

    /// The ids of every process the running game has started (empty when it isn't running).
    pub fn process_ids(&self, game: &GameKey) -> Vec<u32> {
        let proc = self.inner.running.lock().unwrap().get(game).cloned();
        match proc {
            Some(p) => p.process_ids(),
            None => self.inner.found.lock().unwrap().get(game).cloned().unwrap_or_default(),
        }
    }

    /// Compares the programs running now (id and path) with the installed games (and their folders,
    /// or programs for games from this PC). `windows` are the processes with a game-sized window:
    /// something running in a game's folder is only taken for the game once it shows one, so a
    /// launcher or updater isn't. Without `new`, only games already known are followed.
    pub fn notice(&self, processes: &[(u32, String)], installs: &[(GameKey, String)], windows: &[u32], new: bool) {
        let mut changed = Vec::new();
        {
            let (running, starting) = (self.inner.running.lock().unwrap(), self.inner.starting.lock().unwrap());
            let mut found = self.inner.found.lock().unwrap();
            let mut before = std::mem::take(&mut *found);
            for (game, path) in installs {
                if running.contains_key(game) || starting.contains(game) {
                    continue;
                }
                let known = before.remove(game).is_some();
                let pids = in_folder(processes, path);
                let playing = !pids.is_empty() && (known || (new && pids.iter().any(|p| windows.contains(p))));
                if playing {
                    found.insert(game.clone(), pids);
                }
                if playing != known {
                    changed.push((game.clone(), playing));
                }
            }
            changed.extend(before.into_keys().map(|game| (game, false)));
        }
        for (game, playing) in changed {
            tracing::info!(game = %game, playing, "noticed a game WGL didn't start");
            if !playing {
                self.inner.release_display(&game);
            }
            self.inner.events.running_changed(&game, playing);
        }
    }

    /// Puts games in Windows' efficiency mode while another program is in front (`front` is its
    /// process), and takes them out when they are. Turned off, it only undoes what it did.
    pub fn ease(&self, on: bool, front: u32) {
        let mut eased = self.inner.eased.lock().unwrap();
        let mut now = HashMap::new();
        for game in self.running() {
            let pids = self.process_ids(&game);
            let state = (on && !pids.contains(&front), pids);
            match eased.remove(&game) {
                None if !on => continue,
                Some(same) if same == state => {}
                _ => state.1.iter().for_each(|&pid| process::go_easy(pid, state.0)),
            }
            if on {
                now.insert(game, state);
            }
        }
        *eased = now;
    }

    /// `admin`: as administrator, which Windows asks the user about.
    pub async fn launch(&self, game: &GameKey, admin: bool) -> Result<(), String> {
        if self.is_running(game) {
            return Err("Already running".into());
        }
        if !self.inner.starting.lock().unwrap().insert(game.clone()) {
            return Err("Already starting".into());
        }
        let result = self.start(game, admin).await;
        self.inner.starting.lock().unwrap().remove(game);
        result
    }

    async fn start(&self, game: &GameKey, admin: bool) -> Result<(), String> {
        let entry = self.inner.library.find(game).ok_or("That game isn't in your library")?;
        let installed = entry.installed.ok_or("Not installed")?;
        if entry.needs_steam == Some(crate::steam::drm::Need::Yes) {
            return Err("This game needs the Steam app, which WGL doesn't use".into());
        }
        if let Some(l) = entry.game.third_party_launcher {
            return Err(format!("Requires {l}"));
        }
        let store = (self.inner.resolve)(game, installed.account_id.as_deref()).ok_or(NO_OWNER)?;
        let spec = store.launch_spec(game, Path::new(&installed.path)).await.map_err(|e| e.to_string())?;
        tracing::info!(game = %game, exe = %spec.exe.display(), admin, "launching");
        self.inner.switch_display(game);
        let hidden = self.inner.hidden;
        // On its own thread: it can wait as long as Windows' question is on the screen.
        let (events, key, folder) = (self.inner.events.clone(), game.clone(), installed.path.clone());
        let spawned = tokio::task::spawn_blocking(move || {
            events.starting(&key, &spec.exe, Path::new(&folder));
            match (admin, hidden) {
                (true, _) => JobProcess::spawn_admin(&spec, hidden),
                (false, true) => JobProcess::spawn_hidden(&spec),
                (false, false) => JobProcess::spawn(&spec),
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let proc = Arc::new(spawned.inspect_err(|_| self.inner.release_display(game))?);
        self.inner.running.lock().unwrap().insert(game.clone(), proc.clone());
        self.inner.events.running_changed(game, true);
        let started = std::time::Instant::now();

        let inner = self.inner.clone();
        let game = game.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(inner.poll).await;
                let still_ours = inner.running.lock().unwrap().get(&game).is_some_and(|p| Arc::ptr_eq(p, &proc));
                if !still_ours {
                    return; // stopped (and reported) already
                }
                if proc.active_processes() == 0 {
                    // Some games start themselves again outside WGL's reach: those are still running.
                    let pids = in_folder(&Processes::default().look(), &installed.path);
                    let mut running = inner.running.lock().unwrap();
                    if running.remove(&game).is_none() {
                        return; // stopped just now
                    }
                    if !pids.is_empty() {
                        inner.found.lock().unwrap().insert(game, pids);
                        return;
                    }
                    drop(running);
                    tracing::info!(game = %game, "game exited");
                    inner.release_display(&game);
                    inner.events.running_changed(&game, false);
                    inner.events.ended(&game, started.elapsed());
                    return;
                }
            }
        });
        Ok(())
    }

    /// Ends the game and everything it started. Windows can refuse for a game that runs as
    /// administrator or that WGL didn't start: it is still running afterwards.
    pub fn stop(&self, game: &GameKey) {
        let proc = {
            let mut running = self.inner.running.lock().unwrap();
            if running.get(game).is_some_and(|p| !p.terminate()) {
                return;
            }
            running.remove(game)
        };
        if proc.is_none() {
            let path = self.inner.library.find(game).and_then(|e| e.installed).map(|i| i.path);
            // Looked up again: Windows may have given an old id to another program.
            let pids = path.map(|p| in_folder(&Processes::default().look(), &p)).unwrap_or_default();
            let ended = pids.into_iter().map(process::end).fold(true, |all, ok| all && ok);
            if ended && self.inner.found.lock().unwrap().remove(game).is_some() {
                tracing::info!(game = %game, "game stopped");
                self.inner.release_display(game);
                self.inner.events.running_changed(game, false);
            }
        }
        if proc.is_some() {
            tracing::info!(game = %game, "game stopped");
            self.inner.release_display(game);
            self.inner.events.running_changed(game, false);
        }
    }
}

/// The processes whose program is `path`, or in it.
fn in_folder(processes: &[(u32, String)], path: &str) -> Vec<u32> {
    let mut pids: Vec<u32> = processes.iter().filter(|(_, p)| is_within(p, path)).map(|(pid, _)| *pid).collect();
    pids.sort_unstable();
    pids
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::db::{games, installs, open_in_memory};
    use crate::library::LibraryService;
    use crate::store::fake::FakeStore;
    use crate::store::{GameKey, LaunchSpec, StoreId};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, bool)>>, Mutex<Vec<Duration>>);
    impl LaunchEvents for Recorder {
        fn running_changed(&self, game: &GameKey, running: bool) {
            self.0.lock().unwrap().push((game.id.clone(), running));
        }
        fn ended(&self, _: &GameKey, ran: Duration) {
            self.1.lock().unwrap().push(ran);
        }
    }

    fn ping(seconds: u32) -> LaunchSpec {
        LaunchSpec {
            exe: PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into())),
            args: ["/c", "start", "/b", "ping", "-n", &(seconds + 1).to_string(), "127.0.0.1"].iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
        }
    }

    fn key(id: &str) -> GameKey {
        GameKey { store: StoreId::Epic, id: id.into() }
    }

    fn rig(third_party: Option<&str>, installed: bool, seconds: u32) -> (LaunchManager, Arc<Recorder>) {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        {
            let c = db.lock().unwrap();
            games::upsert_many(
                &c,
                &[games::GameRow {
                    store: "epic".into(),
                    store_game_id: "g".into(),
                    title: "Game".into(),
                    art_url: None,
                    install_size: None,
                    third_party: third_party.map(str::to_string),
                    extra_json: None,
                    owners: Vec::new(),
                }],
            )
            .unwrap();
            if installed {
                installs::put(
                    &c,
                    &installs::InstallRow { store: "epic".into(), store_game_id: "g".into(), path: std::env::temp_dir().join("wgl-no-such-game").to_string_lossy().into(), build: "1".into(), size: 1, account_id: None },
                )
                .unwrap();
            }
        }
        let mut fake = FakeStore::new(StoreId::Epic);
        fake.launch_delay = Duration::from_millis(300);
        let store = Arc::new(fake);
        *store.launch.lock().unwrap() = Some(ping(seconds));
        let library = Arc::new(LibraryService::new(crate::accounts::AccountRegistry::with_stores(db.clone(), vec![store.clone()]), db));
        let s: Arc<dyn crate::store::Store> = store;
        let resolve: crate::store::StoreResolver = Arc::new(move |_: &GameKey, _: Option<&str>| Some(s.clone()));
        let events = Arc::new(Recorder::default());
        let mgr = LaunchManager::new(resolve, library, events.clone(), Duration::from_millis(100), true);
        (mgr, events)
    }

    async fn until_one(ev: &Recorder) -> Duration {
        wait_until(|| !ev.1.lock().unwrap().is_empty(), Duration::from_secs(2)).await;
        ev.1.lock().unwrap()[0]
    }

    async fn wait_until(mut f: impl FnMut() -> bool, max: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < max {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        f()
    }

    #[tokio::test]
    async fn a_game_runs_until_its_processes_exit() {
        let (mgr, ev) = rig(None, true, 2);
        mgr.launch(&key("g"), false).await.unwrap();
        assert!(mgr.is_running(&key("g")));
        assert_eq!(mgr.running(), vec![key("g")]);
        // The stub (cmd) exits at once; the game (ping) keeps it running.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(mgr.is_running(&key("g")));
        assert!(wait_until(|| !mgr.is_running(&key("g")), Duration::from_secs(8)).await, "never noticed the exit");
        assert_eq!(*ev.0.lock().unwrap(), vec![("g".to_string(), true), ("g".to_string(), false)]);
        assert!(until_one(&ev).await >= Duration::from_millis(800), "how long it ran is reported");
    }

    #[tokio::test]
    async fn notices_games_started_without_wgl() {
        let (mgr, ev) = rig(None, true, 4);
        let installs = [(key("a"), r"C:\Games\A".to_string()), (GameKey { store: StoreId::Local, id: "b".into() }, r"D:\B\b.exe".to_string())];
        let on = |list: &[(u32, &str)]| list.iter().map(|(id, p)| (*id, p.to_string())).collect::<Vec<_>>();
        let said = || std::mem::take(&mut *ev.0.lock().unwrap());
        // Its launcher first: no game window yet. The other program is only near the local game.
        let launcher = on(&[(5, r"c:\games\a\launcher.exe"), (6, r"D:\B\other.exe"), (7, r"C:\Games\AB\x.exe")]);
        mgr.notice(&launcher, &installs, &[6, 7], true);
        assert!(mgr.running().is_empty() && said().is_empty());
        let game = on(&[(5, r"c:\games\a\launcher.exe"), (8, r"C:\Games\A\bin\game.exe")]);
        mgr.notice(&game, &installs, &[8], false);
        assert!(mgr.running().is_empty(), "turned off");
        mgr.notice(&game, &installs, &[8], true);
        assert_eq!((mgr.process_ids(&key("a")), said()), (vec![5, 8], vec![("a".into(), true)]));
        assert_eq!(mgr.launch(&key("a"), false).await.unwrap_err(), "Already running");
        mgr.notice(&game, &installs, &[], false);
        assert!(said().is_empty(), "minimised, or noticing turned off: it still runs");
        mgr.notice(&on(&[(9, r"d:\b\B.EXE")]), &installs, &[9], true);
        assert_eq!(said(), vec![("a".into(), false), ("b".into(), true)]);
        mgr.notice(&[], &[], &[], true);
        assert_eq!(said(), vec![("b".into(), false)], "removed from WGL");
        // One WGL started itself isn't noticed twice.
        mgr.launch(&key("g"), false).await.unwrap();
        said();
        mgr.notice(&on(&[(3, r"C:\G\g.exe")]), &[(key("g"), r"C:\G".into())], &[3], true);
        assert!(said().is_empty());
        mgr.stop(&key("g"));
    }

    #[tokio::test]
    async fn eases_a_game_only_while_something_else_is_in_front() {
        let (mgr, _) = rig(None, true, 6);
        mgr.launch(&key("g"), false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let pid = mgr.process_ids(&key("g"))[0];
        mgr.ease(false, 0);
        assert!(mgr.inner.eased.lock().unwrap().is_empty(), "turned off, games are left alone");
        for (on, front, easy) in [(true, 0, true), (true, pid, false), (true, 0, true), (false, 0, false)] {
            mgr.ease(on, front);
            assert_eq!(process::is_easy(pid), Some(easy), "{on} {front}");
        }
        mgr.stop(&key("g"));
    }

    #[tokio::test]
    async fn play_twice_does_not_start_a_second_copy() {
        let (mgr, ev) = rig(None, true, 4);
        mgr.launch(&key("g"), false).await.unwrap();
        assert_eq!(mgr.launch(&key("g"), false).await.unwrap_err(), "Already running");
        assert_eq!(ev.0.lock().unwrap().len(), 1);
        mgr.stop(&key("g"));
    }

    #[tokio::test]
    async fn a_game_run_as_administrator_is_followed_and_stopped() {
        let (mgr, _) = rig(None, true, 8);
        mgr.launch(&key("g"), true).await.unwrap();
        assert_eq!(mgr.process_ids(&key("g")).len(), 1);
        mgr.stop(&key("g"));
        assert!(!mgr.is_running(&key("g")));
    }

    #[tokio::test]
    async fn a_game_windows_wont_let_wgl_close_stays_running_until_it_exits() {
        let (mgr, _) = rig(None, true, 1);
        let game = JobProcess::spawn_hidden(&LaunchSpec { exe: std::env::var("ComSpec").unwrap().into(), args: ["/c", "ping", "-n", "8", "127.0.0.1"].map(String::from).to_vec(), cwd: std::env::temp_dir() }).unwrap();
        mgr.inner.running.lock().unwrap().insert(key("g"), Arc::new(JobProcess::follow(game.process_ids()[0])));
        mgr.stop(&key("g"));
        assert!(mgr.is_running(&key("g")), "it is still open, so it must not look closed");
        game.terminate();
    }

    #[tokio::test]
    async fn a_second_press_while_starting_says_so() {
        let (mgr, _) = rig(None, true, 4);
        let m2 = mgr.clone();
        let first = tokio::spawn(async move { m2.launch(&key("g"), false).await });
        tokio::time::sleep(Duration::from_millis(50)).await; // first is inside launch_spec's delay
        assert_eq!(mgr.launch(&key("g"), false).await.unwrap_err(), "Already starting");
        first.await.unwrap().unwrap();
        mgr.stop(&key("g"));
    }

    #[tokio::test]
    async fn stop_ends_the_game() {
        let (mgr, ev) = rig(None, true, 30);
        mgr.launch(&key("g"), false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        mgr.stop(&key("g"));
        assert!(wait_until(|| !mgr.is_running(&key("g")), Duration::from_millis(500)).await);
        assert_eq!(ev.0.lock().unwrap().last(), Some(&("g".to_string(), false)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(ev.1.lock().unwrap().is_empty(), "Stop isn't the game ending by itself");
    }

    #[derive(Default)]
    struct FakeDisplay {
        calls: Mutex<Vec<String>>,
        fail: bool,
    }
    impl crate::display::DisplayControl for FakeDisplay {
        fn apply(&self, res: crate::display::Resolution) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("apply {res}"));
            if self.fail { Err("no".into()) } else { Ok(()) }
        }
        fn restore(&self) {
            self.calls.lock().unwrap().push("restore".into());
        }
    }

    fn with_res(mgr: &LaunchManager, fail: bool, res: Option<(u32, u32)>) -> Arc<FakeDisplay> {
        let d = Arc::new(FakeDisplay { fail, ..Default::default() });
        let dc: Arc<dyn crate::display::DisplayControl> = d.clone();
        mgr.set_display(dc, Arc::new(move |_: &GameKey| res.map(|(width, height)| crate::display::Resolution { width, height })));
        d
    }

    #[tokio::test]
    async fn switches_the_screen_for_the_game_and_back_when_it_exits() {
        let (mgr, _) = rig(None, true, 1);
        let d = with_res(&mgr, false, Some((1280, 720)));
        mgr.launch(&key("g"), false).await.unwrap();
        assert_eq!(*d.calls.lock().unwrap(), vec!["apply 1280x720"]);
        assert!(wait_until(|| !mgr.is_running(&key("g")), Duration::from_secs(8)).await);
        assert_eq!(*d.calls.lock().unwrap(), vec!["apply 1280x720", "restore"]);
    }

    #[tokio::test]
    async fn stop_puts_the_screen_back_too() {
        let (mgr, _) = rig(None, true, 30);
        let d = with_res(&mgr, false, Some((1920, 1080)));
        mgr.launch(&key("g"), false).await.unwrap();
        mgr.stop(&key("g"));
        assert_eq!(*d.calls.lock().unwrap(), vec!["apply 1920x1080", "restore"]);
    }

    #[tokio::test]
    async fn no_resolution_chosen_leaves_the_screen_alone() {
        let (mgr, _) = rig(None, true, 30);
        let d = with_res(&mgr, false, None);
        mgr.launch(&key("g"), false).await.unwrap();
        mgr.stop(&key("g"));
        assert!(d.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_switch_still_starts_the_game_and_restores_nothing() {
        let (mgr, _) = rig(None, true, 30);
        let d = with_res(&mgr, true, Some((640, 480)));
        mgr.launch(&key("g"), false).await.unwrap();
        assert!(mgr.is_running(&key("g")));
        mgr.stop(&key("g"));
        assert_eq!(*d.calls.lock().unwrap(), vec!["apply 640x480"]);
    }

    #[tokio::test]
    async fn refuses_games_that_are_not_installed_or_need_another_launcher() {
        let (mgr, _) = rig(None, false, 1);
        assert_eq!(mgr.launch(&key("g"), false).await.unwrap_err(), "Not installed");
        let (mgr, _) = rig(Some("EA app"), true, 1);
        assert_eq!(mgr.launch(&key("g"), false).await.unwrap_err(), "Requires EA app");
        assert!(!mgr.is_running(&key("g")));
    }
}
