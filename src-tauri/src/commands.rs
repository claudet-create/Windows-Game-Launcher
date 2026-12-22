//! Tauri commands: the only way the UI talks to the core.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::accounts::{AccountInfo, AccountRegistry};
use crate::db::{installs, settings, Connection};
use crate::downloads::{DownloadEvents, DownloadManager, JobKind, JobView, RateLimiter};
use crate::epic::auth;
use crate::install::paths::{is_within, long_path};
use crate::launch::{LaunchEvents, LaunchManager};
use crate::library::{LibraryEntry, LibraryService, StoreLibraryResult};
use crate::store::{GameKey, StoreId};

pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub accounts: Arc<AccountRegistry>,
    pub library: Arc<LibraryService>,
    pub downloads: DownloadManager,
    pub limiter: Arc<RateLimiter>,
    pub art_cache: PathBuf,
    pub launches: LaunchManager,
    pub notify: Arc<std::sync::atomic::AtomicBool>,
    pub perf: Arc<crate::perf::PerfMonitor>,
    pub framegen: Arc<crate::framegen::FramegenManager>,
    /// Ends the Steam sign-in that is showing a code, if there is one.
    pub steam_signin: Mutex<tokio_util::sync::CancellationToken>,
    /// Running games NVIDIA makes the generated frames for.
    pub nvidia: Mutex<std::collections::HashSet<GameKey>>,
    pub local: Arc<crate::local::LocalGames>,
    /// Pictures the user chose for their own games.
    pub local_art: PathBuf,
    /// Games' own settings files, from before the optimizer changed them.
    pub settings_backups: PathBuf,
}

pub const EVT_DOWNLOADS: &str = "downloads://changed";
pub const EVT_RUNNING: &str = "games://running";
/// WGL changed a setting by itself (the performance panel's shortcut).
pub const EVT_SETTINGS: &str = "settings://changed";

#[derive(Clone, Serialize)]
struct RunningPayload {
    game: String,
    running: bool,
}

/// Forwards game start/exit to the UI.
pub struct TauriLaunchEvents(pub AppHandle);

impl LaunchEvents for TauriLaunchEvents {
    fn running_changed(&self, game: &GameKey, running: bool) {
        let _ = self.0.emit(EVT_RUNNING, RunningPayload { game: game.to_string(), running });
        sync_overlay(&self.0);
        sync_framegen(&self.0, game, running);
        hold_downloads(&self.0);
    }

    fn ended(&self, game: &GameKey, ran: std::time::Duration) {
        let Some(state) = self.0.try_state::<AppState>().filter(|_| game.store == StoreId::Steam) else { return };
        if crate::steam::note_run(&state.db.lock().unwrap(), game, ran) == Some(crate::steam::drm::Need::Probably) {
            let _ = self.0.emit(EVT_NOTE, "It closed straight away. It may need the Steam app, or one of the parts listed on its page.");
        }
        let _ = self.0.emit(EVT_LIBRARY, ());
    }

    /// NVIDIA's driver reads its settings when a program starts, so they are set before.
    fn starting(&self, game: &GameKey, exe: &Path, folder: &Path) {
        use crate::{db::game_prefs, nvidia};
        let Some(state) = self.0.try_state::<AppState>() else { return };
        if let Err(e) = size_window(&state, game) {
            tracing::warn!(game = %game, error = %e, "couldn't set the game's window size");
            let _ = self.0.emit(EVT_NOTE, "Couldn't set this game's resolution for upscaling. Set it in the game.");
        }
        let (own, generates, before) = {
            let db = state.db.lock().unwrap();
            let own = game_prefs::framegen(&db, game);
            (own, crate::framegen::wants_nvidia(&settings::load(&db).framegen, own), game_prefs::nvidia(&db, game))
        };
        let generates = generates && nvidia::supported();
        let limit = own.limit.filter(|_| nvidia::present());
        let found = if generates || limit.is_some() { nvidia::look(folder) } else { nvidia::Found::default() };
        let programs: Vec<&Path> = std::iter::once(exe).chain(found.shipping.iter().map(PathBuf::as_path)).collect();
        let smooth = (generates && !found.own).then_some((nvidia::SMOOTH_MOTION, 1));
        let wanted: Vec<(u32, u32)> = smooth.into_iter().chain(limit.map(|fps| (nvidia::FRAME_LIMIT, fps))).collect();
        let done = nvidia::sync(&programs, &wanted, &before);
        match &done {
            Ok(changes) if *changes != before => {
                if let Err(e) = game_prefs::set_nvidia(&state.db.lock().unwrap(), game, changes) {
                    tracing::warn!(game = %game, error = %e, "couldn't note what changed in NVIDIA's settings");
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(game = %game, error = %e, "couldn't change NVIDIA's settings");
                if limit.is_some() {
                    let _ = self.0.emit(EVT_NOTE, "Couldn't set this game's frame limit in NVIDIA's settings");
                }
            }
        }
        // If it didn't work, WGL's own frame generation runs.
        let nvidia = generates && (found.own || done.is_ok());
        tracing::info!(game = %game, nvidia_generates = nvidia, own = found.own, limit, "NVIDIA's settings are ready");
        if nvidia {
            state.nvidia.lock().unwrap().insert(game.clone());
        } else {
            state.nvidia.lock().unwrap().remove(game);
        }
    }
}

/// Gives a game that WGL is going to upscale a smaller window, or puts the player's own back.
/// shortcut: an old game that Windows enlarges with the screen's scale gets a window that much bigger, start it DPI aware if one turns up.
fn size_window(state: &AppState, game: &GameKey) -> Result<(), String> {
    use crate::{db::game_prefs, optimizer::{set_window, Look}};
    let (want, before) = {
        let db = state.db.lock().unwrap();
        let own = game_prefs::framegen(&db, game);
        let upscales = crate::framegen::effective(&settings::load(&db).framegen, own, false).is_some_and(|o| o.upscale) && crate::framegen::supported();
        // With a launch resolution the whole screen is already smaller.
        let screen = crate::display::SystemDisplay::current().filter(|_| upscales && game_prefs::launch_resolution(&db, game).is_none());
        (screen.and_then(|s| Some((own.window.on(s)?, s))), game_prefs::window(&db, game))
    };
    if want.is_none() && before.is_none() {
        return Ok(());
    }
    let found = match want.map(|_| look_for_settings(state, game)).transpose()? {
        Some(Look::Ready(found)) => Some(found),
        _ => None,
    };
    set_window(found.as_ref(), want, before.as_ref(), &backups(state, game), |r| game_prefs::set_window(&state.db.lock().unwrap(), game, r).map_err(|e| e.to_string()))
}

/// Starts WGL Upscaling for a game that just started (if it uses it), or stops it.
pub fn sync_framegen(app: &AppHandle, game: &GameKey, running: bool) {
    let Some(state) = app.try_state::<AppState>() else { return };
    if !running {
        state.framegen.stop(game);
        state.nvidia.lock().unwrap().remove(game);
        return;
    }
    let started_with = state.nvidia.lock().unwrap().contains(game);
    let opts = {
        let db = state.db.lock().unwrap();
        // A game started without WGL keeps what WGL set for it last time.
        let nvidia = started_with || crate::db::game_prefs::nvidia(&db, game).iter().any(|c| c.setting == crate::nvidia::SMOOTH_MOTION);
        let s = settings::load(&db);
        crate::framegen::effective(&s.framegen, crate::db::game_prefs::framegen(&db, game), nvidia).or(s.overlay.counts_frames().then_some(crate::framegen::COUNT))
    };
    let Some(opts) = opts else { return };
    if !crate::framegen::supported() {
        tracing::info!(game = %game, "WGL Upscaling needs a newer Windows");
        return;
    }
    let (launches, g) = (state.launches.clone(), game.clone());
    let find = move || crate::framegen::window::pick(&crate::framegen::window::game_windows(), &launches.process_ids(&g));
    state.framegen.start(game.clone(), opts, Box::new(find));
}

/// Starts or stops counting the running games' frames when the performance panel's choices change.
pub fn sync_counting(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else { return };
    let counts = settings::load(&state.db.lock().unwrap()).overlay.counts_frames();
    for game in state.launches.running() {
        if counts && !state.framegen.supervising(&game) {
            sync_framegen(app, &game, true);
        } else if !counts && state.framegen.only_counts(&game) {
            state.framegen.stop(&game);
        }
    }
}

/// Makes downloads wait while a game runs, if the user wants that.
fn hold_downloads(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else { return };
    let hold = settings::load(&state.db.lock().unwrap()).hold_downloads && !state.launches.running().is_empty();
    if state.downloads.hold(hold) {
        let _ = app.emit(EVT_NOTE, "Downloads are waiting until you finish playing");
    }
}

/// Shows the performance overlay while a game runs (if it's turned on), hides it otherwise.
pub fn sync_overlay(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else { return };
    let overlay = settings::load(&state.db.lock().unwrap()).overlay;
    crate::overlay::sync(app, crate::overlay::should_show(overlay.enabled, state.launches.running().len()), overlay.corner);
}

/// A game whose install, update or repair is unfinished may have half-written files.
pub fn ensure_no_active_download(jobs: &[JobView], key: &GameKey) -> Result<(), String> {
    use crate::downloads::JobState;
    let busy = jobs.iter().any(|j| &j.game == key && matches!(j.state, JobState::Active | JobState::Queued | JobState::Paused));
    if busy { Err("Wait for its download to finish".into()) } else { Ok(()) }
}

pub fn ensure_not_running(launches: &LaunchManager, key: &GameKey) -> Result<(), String> {
    if launches.is_running(key) { Err("Close the game first".into()) } else { Ok(()) }
}

/// Forwards download changes to the UI, and shows a Windows notification when a job starts,
/// finishes or runs into trouble (see `downloads::notify`).
pub struct TauriDownloadEvents {
    app: AppHandle,
    last: Mutex<std::collections::HashMap<i64, crate::downloads::JobState>>,
    notify: Arc<std::sync::atomic::AtomicBool>,
}

impl TauriDownloadEvents {
    pub fn new(app: AppHandle, notify: Arc<std::sync::atomic::AtomicBool>) -> Self {
        TauriDownloadEvents { app, last: Mutex::new(Default::default()), notify }
    }
}

impl DownloadEvents for TauriDownloadEvents {
    fn job_changed(&self, job: &JobView) {
        let _ = self.app.emit(EVT_DOWNLOADS, job);
        let prev = self.last.lock().unwrap().insert(job.id, job.state);
        if !self.notify.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if let Some(n) = crate::downloads::notify::note_for(prev, job) {
            use tauri_plugin_notification::NotificationExt;
            let _ = self.app.notification().builder().title(&n.title).body(&n.body).show();
        }
    }
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A folder name Windows accepts, made from a game title.
pub fn sanitize_folder_name(title: &str) -> String {
    // "A/B" titles keep their word break; other forbidden characters are dropped.
    let cleaned: String = title
        .chars()
        .map(|c| if c == '/' { ' ' } else { c })
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') && !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_end_matches(['.', ' ']).trim().to_string();
    if trimmed.is_empty() {
        return "Game".into();
    }
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&trimmed)) {
        return format!("{trimmed}_");
    }
    trimmed
}

pub fn default_install_dir(root: &Path, store: StoreId, title: &str) -> PathBuf {
    root.join(store.display_name()).join(sanitize_folder_name(title))
}

/// WGL didn't put a local game's files there, so it must never delete them.
fn never_local(key: &GameKey) -> Result<(), String> {
    if key.store == StoreId::Local { Err("WGL never deletes the files of a game you added yourself".into()) } else { Ok(()) }
}

/// Another game in WGL that lives in `dir`; uninstalling this one would delete it.
fn other_game_in(conn: &Connection, key: &GameKey, dir: &str) -> Result<Option<String>, String> {
    let rows = installs::list(conn).map_err(|e| e.to_string())?;
    Ok(rows.into_iter().find(|r| (r.store.as_str(), &r.store_game_id) != (key.store.as_str(), &key.id) && is_within(&r.path, dir)).map(|r| r.path))
}

fn holds_only(conn: &Connection, key: &GameKey, dir: &str) -> Result<(), String> {
    match other_game_in(conn, key, dir)? {
        Some(other) => Err(format!("This game's folder also holds another game in your library ({other}). Move that one, or remove it from WGL, first.")),
        None => Ok(()),
    }
}

/// Whether a game may be installed into `dir`: uninstalling deletes the whole folder, so nothing
/// else may be in it, or have it inside.
fn check_folder(conn: &Connection, key: &GameKey, dir: &Path) -> Result<(), String> {
    use crate::install::archive;
    let path = dir.to_string_lossy();
    let taken = || Err(format!("{path} already has something in it. Choose another folder."));
    let installed = installs::list(conn).map_err(|e| e.to_string())?.into_iter().map(|r| (r.store, r.store_game_id, r.path));
    let queued = crate::db::queue::list_ordered(conn).map_err(|e| e.to_string())?.into_iter().filter(|r| r.state != "done").map(|r| (r.store, r.store_game_id, r.dir));
    for (store, id, theirs) in installed.chain(queued) {
        // A local game's record is its program, so only that being in here matters.
        if (store.as_str(), &id) != (key.store.as_str(), &key.id) && (is_within(&theirs, &path) || (store != "local" && is_within(&path, &theirs))) {
            return taken();
        }
    }
    // What an earlier try of WGL's left can be carried on with.
    let ours = [".wgl", archive::WORK, archive::LIST].iter().any(|n| dir.join(n).exists());
    let empty = std::fs::read_dir(long_path(dir.to_path_buf())).map(|mut d| d.next().is_none()).unwrap_or(!dir.exists());
    if ours || empty { Ok(()) } else { taken() }
}

/// `dir`, or the first "dir (2)", "dir (3)"… the game may be installed into.
fn free_folder(conn: &Connection, key: &GameKey, dir: PathBuf) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    std::iter::once(dir.clone()).chain((2..100).map(|n| dir.with_file_name(format!("{name} ({n})")))).find(|d| check_folder(conn, key, d).is_ok()).unwrap_or(dir)
}

/// Deletes the game's folder and its install record. Not installed is not an error.
pub fn uninstall(conn: &Connection, key: &GameKey) -> Result<(), String> {
    never_local(key)?;
    let Some(row) = installs::get(conn, key.store.as_str(), &key.id).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    holds_only(conn, key, &row.path)?;
    let path = long_path(PathBuf::from(&row.path));
    match std::fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Couldn't delete {}: {e}", row.path)),
    }
    installs::delete(conn, key.store.as_str(), &key.id).map_err(|e| e.to_string())
}

/// Like `uninstall`, with the folder removal injected (tests check the lock isn't held).
pub fn uninstall_with(
    db: &Arc<Mutex<Connection>>,
    key: &GameKey,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    never_local(key)?;
    // The lock is taken only to read and to delete the record, never while files are removed,
    // so the rest of the app keeps working during a long delete.
    let row = installs::get(&db.lock().unwrap(), key.store.as_str(), &key.id).map_err(|e| e.to_string())?;
    let Some(row) = row else { return Ok(()) };
    holds_only(&db.lock().unwrap(), key, &row.path)?;
    let path = long_path(PathBuf::from(&row.path));
    match remove(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Couldn't delete {}: {e}", row.path)),
    }
    installs::delete(&db.lock().unwrap(), key.store.as_str(), &key.id).map_err(|e| e.to_string())
}

fn parse_key(s: &str) -> Result<GameKey, String> {
    s.parse()
}

pub const EVT_ACCOUNTS: &str = "accounts://changed";
pub const EVT_ACCOUNTS_INFO: &str = "accounts://info";
/// A message to show at the bottom of the window.
pub const EVT_NOTE: &str = "app://note";
pub const EVT_LIBRARY: &str = "library://changed";
const EPIC_LOGIN_LABEL: &str = "epic-login";
const GOG_LOGIN_LABEL: &str = "gog-login";
const AMAZON_LOGIN_LABEL: &str = "amazon-login";

fn parse_store(s: &str) -> Result<StoreId, String> {
    StoreId::parse(s).ok_or_else(|| format!("unknown store: {s}"))
}

/// Script injected into the Epic sign-in window. On Epic's redirect page (JSON holding the
/// authorization code) it navigates to WGL's callback address with the code; the window's
/// navigation handler catches that before any request is made. Nothing runs on other pages.
const EPIC_LOGIN_SCRIPT: &str = r#"
(function () {
  function send() {
    if (location.hostname !== 'www.epicgames.com' || location.pathname !== '/id/api/redirect') return;
    var text = document.body ? document.body.innerText : '';
    var m = /"authorizationCode"\s*:\s*"([0-9A-Za-z_-]{6,})"/.exec(text);
    if (m) location.replace('https://wgl-callback.invalid/epic?code=' + encodeURIComponent(m[1]));
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', send);
  else send();
})();
"#;

/// Opens the Epic sign-in window. `replacing` is the account being signed in again, if any.
async fn epic_begin_login(app: AppHandle, replacing: Option<String>) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(EPIC_LOGIN_LABEL) {
        let _ = w.set_focus();
        return Ok(());
    }
    let url = auth::LOGIN_URL.parse().map_err(|e| format!("{e}"))?;
    let app_nav = app.clone();
    WebviewWindowBuilder::new(&app, EPIC_LOGIN_LABEL, WebviewUrl::External(url))
        .on_navigation(move |url| {
            if !auth::is_callback(url) {
                return true;
            }
            let code = auth::callback_code(url);
            let app = app_nav.clone();
            let replacing = replacing.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(w) = app.get_webview_window(EPIC_LOGIN_LABEL) {
                    let _ = w.close();
                }
                let state = app.state::<AppState>();
                let result = match code {
                    Some(c) => finish_epic_login(&app, &state, &c, replacing.as_deref()).await,
                    None => Err("Epic didn't return a sign-in code".to_string()),
                };
                if let Err(e) = result {
                    let _ = app.emit("accounts://error", e);
                }
            });
            false
        })
        .title("Sign in to Epic Games")
        .inner_size(520.0, 760.0)
        .incognito(true)
        .initialization_script(EPIC_LOGIN_SCRIPT)
        // "Sign in with Apple/Google/Xbox/..." opens a pop-up; let secure ones open so those work.
        .on_new_window(|url, _features| {
            if url.scheme() == "https" {
                tauri::webview::NewWindowResponse::Allow
            } else {
                tauri::webview::NewWindowResponse::Deny
            }
        })
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn finish_epic_login(app: &AppHandle, state: &AppState, code: &str, replacing: Option<&str>) -> Result<String, String> {
    tracing::info!("epic sign-in: exchanging code");
    let login = state.accounts.epic_login(code, replacing).await.map_err(|e| {
        tracing::warn!(error = %e, "epic sign-in failed");
        e.to_string()
    })?;
    tracing::info!("epic sign-in: linked");
    Ok(after_sign_in(app, state, login))
}

/// Announces a finished sign-in and refreshes the library in the background.
fn after_sign_in(app: &AppHandle, state: &AppState, login: crate::accounts::SignIn) -> String {
    let _ = app.emit(EVT_ACCOUNTS, ());
    if login.was_linked {
        let _ = app.emit(EVT_ACCOUNTS_INFO, already_linked_message(&login.display_name));
    }
    let library = state.library.clone();
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        library.refresh().await;
        let _ = app2.emit(EVT_LIBRARY, ());
    });
    login.display_name
}

/// Opens the GOG sign-in window. GOG redirects to `embed.gog.com/on_login_success?code=...`; that
/// navigation is caught here (nothing is requested) and the code is exchanged. No page script.
async fn gog_begin_login(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(GOG_LOGIN_LABEL) {
        let _ = w.set_focus();
        return Ok(());
    }
    let url = crate::gog::auth::LOGIN_URL.parse().map_err(|e| format!("{e}"))?;
    let app_nav = app.clone();
    WebviewWindowBuilder::new(&app, GOG_LOGIN_LABEL, WebviewUrl::External(url))
        .on_navigation(move |url| {
            if !crate::gog::auth::is_redirect(url) {
                return true;
            }
            let code = crate::gog::auth::code_from_redirect(url);
            let app = app_nav.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(w) = app.get_webview_window(GOG_LOGIN_LABEL) {
                    let _ = w.close();
                }
                let state = app.state::<AppState>();
                let result = match code {
                    Some(c) => finish_gog_login(&app, &state, &c).await.map(|_| ()),
                    None => Err("GOG didn't return a sign-in code".to_string()),
                };
                if let Err(e) = result {
                    let _ = app.emit("accounts://error", e);
                }
            });
            false
        })
        .title("Sign in to GOG")
        .inner_size(520.0, 760.0)
        .incognito(true)
        // "Sign in with Google/Facebook/Discord" opens a pop-up; let secure ones open so those work.
        .on_new_window(|url, _features| {
            if url.scheme() == "https" {
                tauri::webview::NewWindowResponse::Allow
            } else {
                tauri::webview::NewWindowResponse::Deny
            }
        })
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn finish_gog_login(app: &AppHandle, state: &AppState, code: &str) -> Result<String, String> {
    tracing::info!("gog sign-in: exchanging code");
    let login = state.accounts.gog_login(code).await.map_err(|e| {
        tracing::warn!(error = %e, "gog sign-in failed");
        e.to_string()
    })?;
    tracing::info!("gog sign-in: linked");
    Ok(after_sign_in(app, state, login))
}

pub fn already_linked_message(name: &str) -> String {
    format!("{name} is already linked \u{2014} signed in again")
}

/// Fallback: the user pastes the code (or the whole redirect page) by hand.
#[tauri::command]
pub async fn epic_login_with_code(
    app: AppHandle,
    state: State<'_, AppState>,
    code: String,
    account_id: Option<String>,
) -> Result<String, String> {
    let Some(code) = auth::extract_code(&code) else {
        tracing::warn!(chars = code.len(), "epic sign-in: no code found in pasted text");
        return Err("No Epic sign-in code found in that text. Copy the whole page and try again.".into());
    };
    finish_epic_login(&app, &state, &code, account_id.as_deref()).await
}

/// Opens the store's sign-in window. `account_id` is the account being signed in again.
#[tauri::command]
pub async fn account_add(app: AppHandle, store: String, account_id: Option<String>) -> Result<(), String> {
    match parse_store(&store)? {
        StoreId::Epic => epic_begin_login(app, account_id).await,
        StoreId::Gog => gog_begin_login(app).await,
        StoreId::Steam => steam_begin_login(app).await,
        StoreId::Itch => Err("Paste an API key to link itch.io".into()),
        StoreId::Amazon => amazon_begin_login(app).await,
        StoreId::Local => Err("Games on this PC don't have accounts".into()),
    }
}

/// Opens Amazon's sign-in page and catches the address it goes to when done.
async fn amazon_begin_login(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(AMAZON_LOGIN_LABEL) {
        let _ = w.set_focus();
        return Ok(());
    }
    let attempt = crate::amazon::Attempt::new();
    let (url, app_nav) = (attempt.url(), app.clone());
    WebviewWindowBuilder::new(&app, AMAZON_LOGIN_LABEL, WebviewUrl::External(url))
        .on_navigation(move |url| {
            let Some(code) = crate::amazon::code_from_redirect(url) else { return true };
            let (app, attempt) = (app_nav.clone(), attempt.clone());
            tauri::async_runtime::spawn(async move {
                if let Some(w) = app.get_webview_window(AMAZON_LOGIN_LABEL) {
                    let _ = w.close();
                }
                let state = app.state::<AppState>();
                match state.accounts.amazon_login(&attempt, &code).await {
                    Ok(login) => {
                        tracing::info!("amazon sign-in: linked");
                        after_sign_in(&app, &state, login);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "amazon sign-in failed");
                        let _ = app.emit("accounts://error", e.to_string());
                    }
                }
            });
            false
        })
        .title("Sign in to Amazon Games")
        .inner_size(520.0, 760.0)
        .incognito(true)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Links itch.io with an API key the user made on its site.
#[tauri::command]
pub async fn itch_login(app: AppHandle, state: State<'_, AppState>, key: String) -> Result<String, String> {
    let login = state.accounts.itch_login(&key).await.map_err(|e| match e {
        crate::store::StoreError::AuthExpired => "itch.io doesn't know that key. Copy it again and try once more.".to_string(),
        e => e.to_string(),
    })?;
    tracing::info!("itch.io: linked");
    Ok(after_sign_in(&app, &state, login))
}

/// Shows sign-in codes on the Accounts page (as `steam://code` events) until one is approved on the
/// phone or `steam_signin_cancel` is called; `steam://closed` ends it.
async fn steam_begin_login(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let cancel = tokio_util::sync::CancellationToken::new();
    std::mem::replace(&mut *state.steam_signin.lock().unwrap(), cancel.clone()).cancel();
    let show = |address: &str| match crate::steam::signin::picture(address) {
        Ok(svg) => drop(app.emit("steam://code", svg)),
        Err(e) => tracing::error!(error = %e, "couldn't draw a Steam sign-in code"),
    };
    let result = crate::steam::signin::sign_in(show, cancel).await.and_then(|s| state.accounts.steam_login(s));
    match result {
        Err(crate::store::StoreError::Cancelled) => return Ok(()),
        Ok(login) => {
            tracing::info!("steam sign-in: linked");
            after_sign_in(&app, &state, login);
        }
        Err(e) => {
            tracing::warn!(error = %e, "steam sign-in failed");
            let _ = app.emit("accounts://error", e.to_string());
        }
    }
    let _ = app.emit("steam://closed", ());
    Ok(())
}

#[tauri::command]
pub fn steam_signin_cancel(state: State<'_, AppState>) {
    state.steam_signin.lock().unwrap().cancel();
}

/// Whether a game needs the Steam app to start; asked before installing it.
#[tauri::command]
pub async fn game_needs_steam(state: State<'_, AppState>, game: String) -> Result<Option<crate::steam::drm::Need>, String> {
    let key = parse_key(&game)?;
    let Some(store) = state.accounts.store_for(&key, None) else { return Ok(None) };
    store.needs_steam(&key).await.map_err(|e| e.to_string())
}

/// Every linked account with its status.
#[tauri::command]
pub fn accounts_list(state: State<'_, AppState>) -> Vec<AccountInfo> {
    state.accounts.list_info()
}

/// Signs one account out and forgets it; the library drops what only it owned.
#[tauri::command]
pub async fn account_remove(app: AppHandle, state: State<'_, AppState>, store: String, account_id: String) -> Result<(), String> {
    state.accounts.remove(parse_store(&store)?, &account_id).await?;
    let _ = app.emit(EVT_ACCOUNTS, ());
    let _ = app.emit(EVT_LIBRARY, ());
    Ok(())
}

#[tauri::command]
pub async fn library_refresh(app: AppHandle, state: State<'_, AppState>) -> Result<Vec<StoreLibraryResult>, String> {
    let r = state.library.refresh().await;
    let _ = app.emit(EVT_LIBRARY, ());
    Ok(r)
}

#[tauri::command(async)]
pub fn library_list(state: State<'_, AppState>) -> Vec<LibraryEntry> {
    state.library.cached()
}

#[tauri::command]
pub async fn downloads_enqueue(
    state: State<'_, AppState>,
    game: String,
    dir: Option<String>,
    kind: String,
) -> Result<i64, String> {
    let key = parse_key(&game)?;
    let kind = JobKind::parse(&kind).ok_or_else(|| format!("unknown job kind: {kind}"))?;
    let entry = state.library.find(&key).ok_or("That game isn't in your library")?;
    let dir = match (dir.filter(|d| !d.trim().is_empty()), &entry.installed) {
        (Some(d), _) => PathBuf::from(d),
        (None, Some(inst)) => PathBuf::from(&inst.path),
        (None, None) => {
            let root = settings::load(&state.db.lock().unwrap()).install_root;
            free_folder(&state.db.lock().unwrap(), &key, default_install_dir(&root, key.store, &entry.game.title))
        }
    };
    if entry.installed.as_ref().is_none_or(|i| Path::new(&i.path) != dir) {
        check_folder(&state.db.lock().unwrap(), &key, &dir)?;
    }
    state.downloads.enqueue(key, dir, kind).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn downloads_pause(state: State<'_, AppState>, id: i64) {
    state.downloads.pause(id);
}

#[tauri::command]
pub fn downloads_resume(state: State<'_, AppState>, id: i64) {
    state.downloads.resume(id);
}

#[tauri::command]
pub fn downloads_cancel(state: State<'_, AppState>, id: i64) {
    state.downloads.cancel(id);
}

#[tauri::command]
pub fn downloads_reorder(state: State<'_, AppState>, id: i64, position: usize) {
    state.downloads.reorder(id, position);
}

#[tauri::command(async)]
pub fn downloads_list(state: State<'_, AppState>) -> Vec<JobView> {
    state.downloads.snapshot()
}

#[tauri::command]
pub fn downloads_clear_done(state: State<'_, AppState>) {
    state.downloads.clear_done();
}

#[derive(Serialize)]
pub struct GameDetail {
    pub entry: LibraryEntry,
    pub latest_build: Option<String>,
    pub update_available: bool,
    pub default_dir: String,
}

#[tauri::command]
pub async fn game_detail(state: State<'_, AppState>, game: String) -> Result<GameDetail, String> {
    let key = parse_key(&game)?;
    let entry = state.library.find(&key).ok_or("That game isn't in your library")?;
    let latest_build = match &entry.installed {
        Some(inst) => match state.accounts.store_for(&key, inst.account_id.as_deref()) {
            Some(s) => s.latest_build(&key).await.ok(),
            None => None,
        },
        None => None,
    };
    let update_available = matches!((&entry.installed, &latest_build), (Some(i), Some(l)) if &i.build != l);
    let root = settings::load(&state.db.lock().unwrap()).install_root;
    let default_dir = free_folder(&state.db.lock().unwrap(), &key, default_install_dir(&root, key.store, &entry.game.title)).to_string_lossy().into_owned();
    Ok(GameDetail { entry, latest_build, update_available, default_dir })
}

/// The store's description of a game, or `None` if it has none or it can't be fetched right now.
#[tauri::command]
pub async fn game_description(state: State<'_, AppState>, game: String) -> Result<Option<String>, String> {
    let key = parse_key(&game)?;
    let installed_by = state.library.find(&key).and_then(|e| e.installed.and_then(|i| i.account_id));
    let Some(store) = state.accounts.store_for(&key, installed_by.as_deref()) else { return Ok(None) };
    match store.description(&key).await {
        Ok(text) => Ok(text),
        Err(e) => {
            tracing::warn!(game = %key, error = %e, "couldn't fetch a game description");
            Ok(None)
        }
    }
}

#[derive(Serialize)]
pub struct DisplayModes {
    /// "1920x1080", largest first.
    pub modes: Vec<String>,
    pub current: Option<String>,
}

/// One reading for the Performance page (it asks about once a second). Runs off the UI thread.
#[tauri::command]
pub async fn perf_snapshot(state: State<'_, AppState>) -> Result<crate::perf::Snapshot, String> {
    let perf = state.perf.clone();
    let mut snap = tauri::async_runtime::spawn_blocking(move || perf.snapshot()).await.map_err(|e| e.to_string())?;
    snap.framegen = state.framegen.stats().map(|(game, fps)| match fps.mode {
        None if crate::nvidia::smooths(&state.launches.process_ids(&game)) => fps.with_smooth_motion(),
        _ => fps,
    });
    Ok(snap)
}

/// Whether this Windows can run WGL Upscaling.
#[tauri::command]
pub fn framegen_supported() -> bool {
    crate::framegen::supported()
}

/// The resolutions the main display offers, and the one it is using now.
#[tauri::command(async)]
pub fn display_modes() -> DisplayModes {
    DisplayModes {
        modes: crate::display::SystemDisplay::modes().iter().map(ToString::to_string).collect(),
        current: crate::display::SystemDisplay::current().map(|r| r.to_string()),
    }
}

#[tauri::command]
pub fn game_resolution_get(state: State<'_, AppState>, game: String) -> Result<Option<String>, String> {
    let key = parse_key(&game)?;
    Ok(crate::db::game_prefs::launch_resolution(&state.db.lock().unwrap(), &key).map(|r| r.to_string()))
}

/// `None` (or an empty string) means "don't change the resolution".
#[tauri::command]
pub fn game_resolution_set(state: State<'_, AppState>, game: String, resolution: Option<String>) -> Result<(), String> {
    let key = parse_key(&game)?;
    let res = match resolution.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(crate::display::Resolution::parse(s).ok_or_else(|| format!("Not a resolution: {s}"))?),
        None => None,
    };
    crate::db::game_prefs::set_launch_resolution(&state.db.lock().unwrap(), &key, res).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn game_admin_get(state: State<'_, AppState>, game: String) -> Result<bool, String> {
    let key = parse_key(&game)?;
    Ok(crate::db::game_prefs::run_as_admin(&state.db.lock().unwrap(), &key))
}

#[tauri::command]
pub fn game_admin_set(state: State<'_, AppState>, game: String, on: bool) -> Result<(), String> {
    let key = parse_key(&game)?;
    crate::db::game_prefs::set_run_as_admin(&state.db.lock().unwrap(), &key, on).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn game_framegen_get(state: State<'_, AppState>, game: String) -> Result<crate::db::game_prefs::GameFramegen, String> {
    let key = parse_key(&game)?;
    Ok(crate::db::game_prefs::framegen(&state.db.lock().unwrap(), &key))
}

#[tauri::command]
pub fn game_framegen_set(state: State<'_, AppState>, game: String, choice: crate::db::game_prefs::GameFramegen) -> Result<(), String> {
    let key = parse_key(&game)?;
    if choice.target.is_some_and(|t| !(30..=1000).contains(&t)) || choice.limit.is_some_and(|l| !(20..=1000).contains(&l)) {
        return Err("That frame rate isn't possible".into());
    }
    crate::db::game_prefs::set_framegen(&state.db.lock().unwrap(), &key, choice).map_err(|e| e.to_string())
}

/// Whether this PC has NVIDIA Smooth Motion.
#[tauri::command(async)]
pub fn nvidia_supported() -> bool {
    crate::nvidia::supported()
}

/// Whether games can have a frame limit: NVIDIA's driver does it.
#[tauri::command(async)]
pub fn limiter_supported() -> bool {
    crate::nvidia::present()
}

/// Which of NVIDIA's frame generations a game gets: "dlss" (its own), "smooth" or none.
#[tauri::command(async)]
pub fn game_nvidia(state: State<'_, AppState>, game: String) -> Result<Option<&'static str>, String> {
    let key = parse_key(&game)?;
    let (path, wanted) = {
        let db = state.db.lock().unwrap();
        let path = installs::get(&db, key.store.as_str(), &key.id).map_err(|e| e.to_string())?.map(|i| i.path);
        (path, crate::framegen::wants_nvidia(&settings::load(&db).framegen, crate::db::game_prefs::framegen(&db, &key)))
    };
    let Some(path) = path.filter(|_| crate::nvidia::supported()) else { return Ok(None) };
    Ok(if crate::nvidia::look(Path::new(&path)).own { Some("dlss") } else { wanted.then_some("smooth") })
}

/// What a game needs on this PC, missing first. None when WGL can't tell.
#[tauri::command]
pub async fn game_needs(state: State<'_, AppState>, game: String) -> Result<Option<Vec<crate::needs::Need>>, String> {
    let key = parse_key(&game)?;
    let Some((title, inst)) = state.library.find(&key).and_then(|e| Some((e.game.title, e.installed?))) else { return Ok(None) };
    let path = PathBuf::from(inst.path);
    let program = match state.accounts.store_for(&key, inst.account_id.as_deref()) {
        Some(store) => store.program(&key, &path).await.ok(),
        None => None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        let program = program.or_else(|| crate::install::archive::find_program(&path, &title))?;
        let folder = if path.is_file() { crate::nvidia::root(&path) } else { &path };
        crate::needs::look(&program, folder, &crate::needs::Pc::from_windows()?)
    })
    .await
    .map_err(|e| e.to_string())
}

/// What the optimizer can do for a game, and what it did.
#[derive(Serialize)]
pub struct OptimizerView {
    /// "ready", "anti_cheat", "start_first" or "unknown".
    state: &'static str,
    /// "", "clean", "fast", "high", "clean_high" or "file".
    choice: String,
    changed: Vec<String>,
    /// The files one from elsewhere may replace.
    files: Vec<String>,
    /// Whether WGL can set the size of its window, for upscaling.
    window: bool,
}

fn backups(state: &AppState, key: &GameKey) -> PathBuf {
    state.settings_backups.join(key.to_string().replace(':', "-"))
}

fn look_for_settings(state: &AppState, key: &GameKey) -> Result<crate::optimizer::Look, String> {
    let path = installs::get(&state.db.lock().unwrap(), key.store.as_str(), &key.id).map_err(|e| e.to_string())?.map(|i| i.path);
    Ok(match (path, crate::optimizer::Dirs::from_windows()) {
        (Some(path), Some(dirs)) => crate::optimizer::look(Path::new(&path), &dirs),
        _ => crate::optimizer::Look::Unknown,
    })
}

#[tauri::command(async)]
pub fn game_optimizer(state: State<'_, AppState>, game: String) -> Result<OptimizerView, String> {
    use crate::optimizer::Look;
    let key = parse_key(&game)?;
    let (name, window, files) = match look_for_settings(&state, &key)? {
        Look::Ready(found) => ("ready", found.sizes(), found.names),
        Look::AntiCheat => ("anti_cheat", false, vec![]),
        Look::StartFirst => ("start_first", false, vec![]),
        Look::Unknown => ("unknown", false, vec![]),
    };
    let record = crate::db::game_prefs::optimized(&state.db.lock().unwrap(), &key);
    let changed = record.iter().flat_map(|r| {
        let swap = r.swap.iter().map(|s| format!("{} is your file", s.file.file_name().unwrap_or_default().to_string_lossy()));
        r.edits.iter().map(|e| format!("{}: {}", e.key, e.after)).chain(swap)
    }).collect();
    Ok(OptimizerView { state: name, changed, choice: record.map(|r| r.choice).unwrap_or_default(), files, window })
}

/// `choice` "" puts the original settings back; "file" uses `file`, a settings file from elsewhere.
#[tauri::command(async)]
pub fn game_optimize(state: State<'_, AppState>, game: String, choice: String, file: Option<PathBuf>) -> Result<(), String> {
    use crate::{db::game_prefs, optimizer::{optimize, Look, Want}};
    let key = parse_key(&game)?;
    ensure_not_running(&state.launches, &key)?;
    let want = match (choice.as_str(), &file) {
        ("", _) => None,
        ("clean", _) => Some(Want::Clean),
        ("fast", _) => Some(Want::Fast),
        ("high", _) => Some(Want::High),
        ("clean_high", _) => Some(Want::CleanHigh),
        ("file", Some(f)) => Some(Want::File(f)),
        _ => return Err("Unknown choice".into()),
    };
    undo_optimizer(&state, &key)?;
    let Some(want) = want else { return Ok(()) };
    let Look::Ready(found) = look_for_settings(&state, &key)? else { return Err("WGL can't change this game's settings".into()) };
    let record = optimize(&found, want, &backups(&state, &key), |r| game_prefs::set_optimized(&state.db.lock().unwrap(), &key, r).map_err(|e| e.to_string()))?;
    tracing::info!(game = %key, choice = record.choice, edits = record.edits.len(), "changed the game's settings");
    Ok(())
}

fn undo_optimizer(state: &AppState, key: &GameKey) -> Result<(), String> {
    use crate::db::game_prefs;
    // Its window first, so a file kept or put back here has the player's own. The next start sets it again.
    if let Some(record) = game_prefs::window(&state.db.lock().unwrap(), key) {
        crate::optimizer::undo(&record)?;
        game_prefs::set_window(&state.db.lock().unwrap(), key, None).map_err(|e| e.to_string())?;
    }
    let Some(record) = game_prefs::optimized(&state.db.lock().unwrap(), key) else { return Ok(()) };
    crate::optimizer::undo(&record)?;
    game_prefs::set_optimized(&state.db.lock().unwrap(), key, None).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn game_uninstall(app: AppHandle, state: State<'_, AppState>, game: String) -> Result<(), String> {
    let key = parse_key(&game)?;
    ensure_not_running(&state.launches, &key)?;
    if state.downloads.snapshot().iter().any(|j| j.game == key && matches!(j.state, crate::downloads::JobState::Active)) {
        return Err("Pause or cancel its download first".into());
    }
    if let Err(e) = undo_optimizer(&state, &key) {
        tracing::warn!(game = %key, error = %e, "couldn't put the game's settings back");
    }
    if key.store == StoreId::Local {
        state.local.remove(&key)?;
        let _ = app.emit(EVT_LIBRARY, ());
        return Ok(());
    }
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || uninstall_with(&db, &key, |p| std::fs::remove_dir_all(p)))
        .await
        .map_err(|e| e.to_string())??;
    let _ = app.emit(EVT_LIBRARY, ());
    Ok(())
}

/// The likely name of a game from its program's path.
#[tauri::command]
pub fn local_guess(exe: PathBuf) -> String {
    crate::local::guess_title(&exe)
}

#[tauri::command]
pub async fn local_search(state: State<'_, AppState>, name: String) -> Result<Vec<crate::local::Match>, String> {
    state.local.search(&name).await.map_err(|e| e.to_string())
}

/// Adds a game from this PC and returns its key.
#[tauri::command]
pub async fn local_add(app: AppHandle, state: State<'_, AppState>, exe: PathBuf, title: String, steam_app: Option<u32>, picture: Option<PathBuf>) -> Result<String, String> {
    let key = state.local.add(&exe, &title, steam_app, picture.as_deref()).await.map_err(|e| e.to_string())?;
    let _ = app.emit(EVT_LIBRARY, ());
    Ok(key.to_string())
}

/// Where a piece of art is cached: `<sha1 of url>.<ext>`.
pub fn art_cache_path(dir: &Path, url: &str) -> PathBuf {
    use sha1::Digest;
    let name = hex::encode(sha1::Sha1::digest(url.as_bytes()));
    let path_part = url.split(['?', '#']).next().unwrap_or("");
    let ext = path_part
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif"))
        .unwrap_or_else(|| "img".into());
    dir.join(format!("{name}.{ext}"))
}

/// The cached file for a `wglart:` request path, or `None` unless the name is exactly
/// `<40 hex chars>.<image ext>` (so nothing outside the art cache can be read).
pub fn art_file(dir: &Path, request_path: &str) -> Option<PathBuf> {
    let name = request_path.strip_prefix('/').unwrap_or(request_path);
    let (stem, ext) = name.split_once('.')?;
    let ok_stem = stem.len() == 40 && stem.bytes().all(|b| b.is_ascii_hexdigit());
    let ok_ext = matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif" | "img");
    (ok_stem && ok_ext).then(|| dir.join(name))
}

pub fn art_mime(bytes: &[u8]) -> &'static str {
    match bytes {
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => "application/octet-stream",
    }
}

/// Serves cached art for `wglart://localhost/<name>` (`http://wglart.localhost/<name>` on Windows).
pub fn serve_art(dir: &Path, request_path: &str) -> tauri::http::Response<Vec<u8>> {
    let resp = |status: u16, mime: &str, body: Vec<u8>| {
        // Found art never changes (hash-named); a miss must not stick after the cache is cleared.
        let cache = if status == 200 { "max-age=31536000, immutable" } else { "no-store" };
        tauri::http::Response::builder()
            .status(status)
            .header("Content-Type", mime)
            .header("Cache-Control", cache)
            .header("X-Content-Type-Options", "nosniff")
            .body(body)
            .unwrap()
    };
    match art_file(dir, request_path).and_then(|p| std::fs::read(p).ok()) {
        Some(bytes) => {
            let mime = art_mime(&bytes);
            resp(200, mime, bytes)
        }
        None => resp(404, "text/plain", b"not found".to_vec()),
    }
}

/// Downloads a game's art once and returns its cache file name (served by `wglart:`).
#[tauri::command]
pub async fn art_get(state: State<'_, AppState>, url: String) -> Result<String, String> {
    if let Some(own) = crate::local::own_picture(&state.local_art, &url) {
        let path = art_cache_path(&state.art_cache, &url);
        std::fs::copy(own, &path).map_err(|e| e.to_string())?;
        return Ok(path.file_name().unwrap_or_default().to_string_lossy().into_owned());
    }
    if !url.starts_with("https://") {
        return Err("art must be https".into());
    }
    let path = art_cache_path(&state.art_cache, &url);
    if !path.exists() {
        let bytes = reqwest::get(&url).await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?.bytes().await.map_err(|e| e.to_string())?;
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(path.file_name().unwrap_or_default().to_string_lossy().into_owned())
}

#[tauri::command]
pub fn art_clear_cache(state: State<'_, AppState>) -> Result<(), String> {
    for e in std::fs::read_dir(&state.art_cache).map_err(|e| e.to_string())?.flatten() {
        let _ = std::fs::remove_file(e.path());
    }
    Ok(())
}

#[tauri::command]
pub async fn game_launch(app: AppHandle, state: State<'_, AppState>, game: String) -> Result<(), String> {
    let key = parse_key(&game)?;
    ensure_no_active_download(&state.downloads.snapshot(), &key)?;
    let admin = crate::db::game_prefs::run_as_admin(&state.db.lock().unwrap(), &key);
    state.launches.launch(&key, admin).await?;
    if settings::load(&state.db.lock().unwrap()).minimize_on_play {
        let _ = app.get_webview_window("main").map(|w| w.minimize());
    }
    Ok(())
}

#[tauri::command(async)]
pub fn game_stop(state: State<'_, AppState>, game: String) -> Result<(), String> {
    let key = parse_key(&game)?;
    state.launches.stop(&key);
    if state.launches.is_running(&key) {
        return Err("Windows won't let WGL close this game. Close it from inside the game.".into());
    }
    Ok(())
}

#[tauri::command]
pub fn games_running(state: State<'_, AppState>) -> Vec<String> {
    state.launches.running().iter().map(|k| k.to_string()).collect()
}

#[tauri::command(async)]
pub fn settings_get(state: State<'_, AppState>) -> settings::Settings {
    settings::load(&state.db.lock().unwrap())
}

#[tauri::command]
pub fn settings_set(app: AppHandle, state: State<'_, AppState>, settings: settings::Settings) -> Result<(), String> {
    let mut s = settings;
    s.max_concurrent = s.max_concurrent.clamp(1, 3);
    settings::save(&state.db.lock().unwrap(), &s).map_err(|e| e.to_string())?;
    state.limiter.set_limit(s.bandwidth_limit_kbps);
    state.downloads.set_max_concurrent(s.max_concurrent);
    state.notify.store(s.notifications, std::sync::atomic::Ordering::Relaxed);
    sync_overlay(&app);
    sync_counting(&app);
    hold_downloads(&app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{installs, open_in_memory};

    #[test]
    fn a_game_never_shares_its_folder_with_another() {
        let conn = open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        let row = |store: &str, id: &str, path: PathBuf| installs::InstallRow { store: store.into(), store_game_id: id.into(), path: path.to_string_lossy().into(), build: "1".into(), size: 0, account_id: None };
        std::fs::create_dir_all(at("Celeste")).unwrap();
        std::fs::write(at("Celeste/Celeste.exe"), b"MZ").unwrap();
        installs::put(&conn, &row("local", "1", at("Celeste/Celeste.exe"))).unwrap();
        installs::put(&conn, &row("itch", "2", at("Other"))).unwrap();
        let key = GameKey { store: StoreId::Itch, id: "9".into() };
        let ok = |p: &str| check_folder(&conn, &key, &at(p)).is_ok();
        for taken in ["Celeste", "celeste", "Other", "Other/Inside", ""] {
            assert!(!ok(taken), "{taken}");
        }
        assert!(ok("Celeste 2") && ok("Oth"));
        assert_eq!(free_folder(&conn, &key, at("Celeste")), at("Celeste (2)"));

        // Files WGL knows nothing about are someone's too; its own unfinished download isn't.
        std::fs::create_dir_all(at("Mine/saves")).unwrap();
        std::fs::create_dir_all(at("Half/.wgl")).unwrap();
        std::fs::create_dir_all(at("Empty")).unwrap();
        assert!(!ok("Mine") && ok("Half") && ok("Empty"));

        // Added after the install: the folder can't be deleted from under it.
        installs::put(&conn, &row("itch", "9", at("Celeste"))).unwrap();
        assert!(uninstall(&conn, &key).unwrap_err().contains("another game"));
        let db = Arc::new(Mutex::new(conn));
        assert!(uninstall_with(&db, &key, |_| panic!("tried to delete")).is_err());
        assert!(at("Celeste/Celeste.exe").is_file());
    }

    #[test]
    fn uninstalling_never_reaches_a_local_games_files() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let dir = tempfile::tempdir().unwrap();
        let row = installs::InstallRow { store: "local".into(), store_game_id: "1".into(), path: dir.path().to_string_lossy().into(), build: "local".into(), size: 0, account_id: None };
        installs::put(&db.lock().unwrap(), &row).unwrap();
        let key = GameKey { store: StoreId::Local, id: "1".into() };
        assert!(uninstall_with(&db, &key, |_| panic!("tried to delete")).is_err());
        assert!(uninstall(&db.lock().unwrap(), &key).is_err());
        assert!(dir.path().is_dir());
    }

    #[test]
    fn art_file_serves_only_cache_names_from_the_cache_folder() {
        let dir = std::path::Path::new(r"C:\cache");
        let name = "699f6809cb832de3adccc858733305411ed30937.img";
        assert_eq!(art_file(dir, &format!("/{name}")), Some(dir.join(name)));
        assert_eq!(art_file(dir, name), Some(dir.join(name)));
        for bad in ["/../secret.txt", "/..%5Csecret.jpg", "/C:/Windows/win.ini", "/abc.jpg", "/699f6809cb832de3adccc858733305411ed30937.exe", ""] {
            assert_eq!(art_file(dir, bad), None, "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_missing_cover_is_not_cached() {
        let tmp = tempfile::tempdir().unwrap();
        let name = "/699f6809cb832de3adccc858733305411ed30937.img";
        let missing = serve_art(tmp.path(), name);
        assert_eq!(missing.status(), 404);
        assert_eq!(missing.headers()["Cache-Control"], "no-store");
        std::fs::write(tmp.path().join(&name[1..]), [0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
        let found = serve_art(tmp.path(), name);
        assert_eq!(found.status(), 200);
        assert_eq!(found.headers()["Content-Type"], "image/jpeg");
    }

    #[test]
    fn art_mime_comes_from_the_file_bytes() {
        assert_eq!(art_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(art_mime(b"\x89PNG\r\n\x1a\n"), "image/png");
        assert_eq!(art_mime(b"RIFF\0\0\0\0WEBP"), "image/webp");
        assert_eq!(art_mime(b"GIF89a"), "image/gif");
        assert_eq!(art_mime(b"???"), "application/octet-stream");
    }

    #[test]
    fn art_cache_path_is_stable_and_keeps_the_extension() {
        let dir = std::path::Path::new(r"C:\cache");
        let a = art_cache_path(dir, "https://cdn1.epicgames.com/x/hades-tall.jpg?h=480");
        assert_eq!(a, art_cache_path(dir, "https://cdn1.epicgames.com/x/hades-tall.jpg?h=480"));
        assert_eq!(a.extension().unwrap(), "jpg");
        assert_eq!(a.parent().unwrap(), dir);
        assert_ne!(a, art_cache_path(dir, "https://cdn1.epicgames.com/x/other.png"));
        assert_eq!(art_cache_path(dir, "https://x/noext").extension().unwrap(), "img");
    }

    #[test]
    fn sanitize_strips_characters_windows_forbids() {
        assert_eq!(sanitize_folder_name("Tom Clancy's: Ghost/Recon?"), "Tom Clancy's Ghost Recon");
        assert_eq!(sanitize_folder_name(r#"A<b>c"d|e*f\g"#), "Abcdefg");
    }

    #[test]
    fn sanitize_handles_reserved_names_and_trailing_dots() {
        assert_eq!(sanitize_folder_name("CON"), "CON_");
        assert_eq!(sanitize_folder_name("nul"), "nul_");
        assert_eq!(sanitize_folder_name("Game. "), "Game");
        assert_eq!(sanitize_folder_name("???"), "Game");
    }

    #[test]
    fn default_dir_is_root_store_title() {
        let d = default_install_dir(std::path::Path::new(r"C:\Games\WGL"), StoreId::Epic, "Hades: Deluxe");
        assert_eq!(d, std::path::PathBuf::from(r"C:\Games\WGL\Epic\Hades Deluxe"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn uninstall_is_refused_while_the_game_runs() {
        use crate::launch::{LaunchEvents, LaunchManager};
        use crate::store::fake::FakeStore;
        struct NoEvents;
        impl LaunchEvents for NoEvents {
            fn running_changed(&self, _: &crate::store::GameKey, _: bool) {}
        }
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        crate::db::games::upsert_many(
            &db.lock().unwrap(),
            &[crate::db::games::GameRow {
                store: "epic".into(),
                store_game_id: "g".into(),
                title: "G".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        installs::put(
            &db.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: "g".into(), path: std::env::temp_dir().to_string_lossy().into(), build: "1".into(), size: 1, account_id: None },
        )
        .unwrap();
        let store = Arc::new(FakeStore::new(StoreId::Epic));
        *store.launch.lock().unwrap() = Some(crate::store::LaunchSpec {
            exe: std::path::PathBuf::from(std::env::var("ComSpec").unwrap()),
            args: ["/c", "start", "/b", "ping", "-n", "30", "127.0.0.1"].iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
        });
        let reg = AccountRegistry::with_stores(db.clone(), vec![store.clone()]);
        let library = Arc::new(LibraryService::new(reg, db));
        let s: Arc<dyn crate::store::Store> = store;
        let resolve: crate::store::StoreResolver = Arc::new(move |_: &crate::store::GameKey, _: Option<&str>| Some(s.clone()));
        let launches = LaunchManager::new(resolve, library, Arc::new(NoEvents), std::time::Duration::from_millis(100), true);
        let key = crate::store::GameKey { store: StoreId::Epic, id: "g".into() };
        assert!(ensure_not_running(&launches, &key).is_ok());
        launches.launch(&key, false).await.unwrap();
        assert_eq!(ensure_not_running(&launches, &key).unwrap_err(), "Close the game first");
        launches.stop(&key);
    }

    #[test]
    fn launching_waits_for_an_unfinished_download_of_that_game() {
        use crate::downloads::{JobKind, JobState, JobView};
        let job = |id: &str, state: JobState| JobView {
            id: 1,
            game: crate::store::GameKey { store: StoreId::Epic, id: id.into() },
            title: id.into(),
            state,
            bytes_done: 0,
            bytes_total: 0,
            speed_bps: 0,
            eta_secs: None,
            error: None,
            kind: JobKind::Update,
            dir: String::new(),
        };
        let key = crate::store::GameKey { store: StoreId::Epic, id: "g".into() };
        for busy in [JobState::Active, JobState::Queued, JobState::Paused] {
            assert_eq!(ensure_no_active_download(&[job("g", busy)], &key).unwrap_err(), "Wait for its download to finish");
        }
        for fine in [JobState::Done, JobState::Failed] {
            assert!(ensure_no_active_download(&[job("g", fine)], &key).is_ok());
        }
        assert!(ensure_no_active_download(&[job("other", JobState::Active)], &key).is_ok());
    }

    #[test]
    fn uninstall_does_not_hold_the_database_while_deleting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Big Game");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        installs::put(
            &db.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: "g".into(), path: dir.to_string_lossy().into(), build: "1".into(), size: 1, account_id: None },
        )
        .unwrap();
        let key = crate::store::GameKey { store: StoreId::Epic, id: "g".into() };
        let db2 = db.clone();
        uninstall_with(&db, &key, |p| {
            assert!(db2.try_lock().is_ok(), "database was locked during the folder delete");
            std::fs::remove_dir_all(p)
        })
        .unwrap();
        assert!(!dir.exists());
        assert_eq!(installs::get(&db.lock().unwrap(), "epic", "g").unwrap(), None);
    }

    #[test]
    fn uninstall_removes_folder_and_record() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Hades [Epic]");
        std::fs::create_dir_all(dir.join("Content")).unwrap();
        std::fs::write(dir.join("Content").join("a.pak"), b"x").unwrap();
        let conn = open_in_memory().unwrap();
        installs::put(
            &conn,
            &installs::InstallRow { store: "epic".into(), store_game_id: "h".into(), path: dir.to_string_lossy().into(), build: "1".into(), size: 1, account_id: None },
        )
        .unwrap();
        let key = crate::store::GameKey { store: StoreId::Epic, id: "h".into() };
        uninstall(&conn, &key).unwrap();
        assert!(!dir.exists());
        assert_eq!(installs::get(&conn, "epic", "h").unwrap(), None);
    }

    #[test]
    fn uninstalling_a_game_that_is_not_installed_is_ok() {
        let conn = open_in_memory().unwrap();
        let key = crate::store::GameKey { store: StoreId::Epic, id: "nope".into() };
        assert!(uninstall(&conn, &key).is_ok());
    }

    #[test]
    fn uninstall_when_the_folder_is_already_gone_still_clears_the_record() {
        let conn = open_in_memory().unwrap();
        installs::put(
            &conn,
            &installs::InstallRow { store: "epic".into(), store_game_id: "h".into(), path: r"C:\definitely\missing\dir".into(), build: "1".into(), size: 1, account_id: None },
        )
        .unwrap();
        let key = crate::store::GameKey { store: StoreId::Epic, id: "h".into() };
        uninstall(&conn, &key).unwrap();
        assert_eq!(installs::get(&conn, "epic", "h").unwrap(), None);
    }
}
