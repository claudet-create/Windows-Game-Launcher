pub mod accounts;
pub mod amazon;
pub mod app;
pub mod commands;
pub mod db;
pub mod display;
pub mod downloads;
pub mod epic;
pub mod fg;
pub mod framegen;
pub mod gog;
pub mod install;
pub mod itch;
pub mod launch;
pub mod library;
pub mod local;
pub mod logging;
pub mod needs;
pub mod nvidia;
pub mod optimizer;
pub mod overlay;
pub mod perf;
pub mod secrets;
pub mod steam;
pub mod store;
pub mod watch;

use std::sync::{Arc, Mutex, OnceLock};

use tauri::Manager;

use crate::accounts::AccountRegistry;
use crate::commands::AppState;
use crate::library::LibraryService;
use crate::secrets::KeyringSecrets;

static BACKDROP: OnceLock<app::window::Backdrop> = OnceLock::new();

#[tauri::command]
fn get_accent_color() -> String {
    app::theme::system_accent().unwrap_or_else(|| "#0067C0".to_string())
}

#[tauri::command]
fn get_backdrop() -> String {
    BACKDROP
        .get()
        .copied()
        .unwrap_or(app::window::Backdrop::Solid)
        .as_str()
        .to_string()
}

fn build_state(handle: tauri::AppHandle) -> Result<AppState, Box<dyn std::error::Error>> {
    let paths = app::paths::AppPaths::from_env()?;
    logging::init_logging(&paths.logs);
    logging::install_panic_hook(&paths.logs);
    tracing::info!("WGL starting");
    let db = Arc::new(Mutex::new(db::open(&paths.db)?));
    let settings = db::settings::load(&db.lock().unwrap());
    let limiter = Arc::new(downloads::RateLimiter::new(settings.bandwidth_limit_kbps));
    let http = reqwest::Client::builder().gzip(true).build()?;
    let secrets = Arc::new(KeyringSecrets::new());
    // The pre-accounts Epic sign-in becomes a linked account before the accounts are loaded.
    match accounts::migrate_legacy_epic(&db.lock().unwrap(), &*secrets) {
        Ok(Some(_)) => tracing::info!("migrated the Epic sign-in to a linked account"),
        Ok(None) => {}
        Err(e) => tracing::error!(error = %e, "couldn't migrate the Epic sign-in"),
    }
    let local_art = paths.art_cache.with_file_name("local-art");
    let local = Arc::new(local::LocalGames::new(db.clone(), http.clone(), local_art.clone()));
    let registry = Arc::new(AccountRegistry::new(db.clone(), secrets, http, limiter.clone()).with_local(local.clone()));
    registry.load();
    let library = Arc::new(LibraryService::new(registry.clone(), db.clone()));
    let launches = launch::LaunchManager::new(
        registry.resolver(),
        library.clone(),
        Arc::new(commands::TauriLaunchEvents(handle.clone())),
        std::time::Duration::from_secs(2),
        false,
    );
    {
        let db = db.clone();
        launches.set_display(
            Arc::new(display::SystemDisplay),
            Arc::new(move |game: &store::GameKey| db::game_prefs::launch_resolution(&db.lock().unwrap(), game)),
        );
    }
    let notify = Arc::new(std::sync::atomic::AtomicBool::new(settings.notifications));
    let framegen = {
        let h = handle.clone();
        Arc::new(framegen::FramegenManager::new(
            framegen::helper_spawner(paths.logs.clone()),
            framegen::Timing::default(),
            Arc::new(move || overlay::raise(&h)),
        ))
    };
    let downloads = downloads::DownloadManager::new(
        registry.resolver(),
        db.clone(),
        Arc::new(commands::TauriDownloadEvents::new(handle, notify.clone())),
        Arc::new(downloads::disk::RealFreeSpace),
        downloads::ManagerConfig { max_concurrent: settings.max_concurrent, ..Default::default() },
    );
    tauri::async_runtime::block_on(downloads.restore());
    let perf = Arc::new(perf::PerfMonitor::new());
    Ok(AppState { db, accounts: registry, library, downloads, limiter, art_cache: paths.art_cache, launches, notify, perf, framegen, steam_signin: Default::default(), nvidia: Default::default(), local, local_art, settings_backups: paths.data.join("settings-backups") })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // First, per the plugin docs: a second copy must not open the same database. It hands
        // over to the running one, which brings its window forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        // Game art comes from WGL's own cache through this scheme (see commands::art_file).
        // Read off the window's thread: a page of covers would hold up scrolling.
        .register_asynchronous_uri_scheme_protocol("wglart", |ctx, req, reply| {
            let cache = ctx.app_handle().try_state::<AppState>().map(|state| state.art_cache.clone());
            tauri::async_runtime::spawn_blocking(move || {
                reply.respond(match cache {
                    Some(dir) => commands::serve_art(&dir, req.uri().path()),
                    None => tauri::http::Response::builder().status(503).body(Vec::new()).unwrap(),
                })
            });
        })
        .setup(|app| {
            let window = app.get_webview_window("main").expect("main window");
            let _ = BACKDROP.set(app::window::apply_backdrop(&window));
            app.manage(build_state(app.handle().clone())?);
            watch::start(app.handle().clone());
            Ok(())
        })
        // Closing WGL quits it, even when the hidden overlay window exists. Games keep running
        // (their job has no kill-on-close) and the upscaling helper stops on its own.
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed) && overlay::quits_app(window.label()) {
                if let Some(state) = window.app_handle().try_state::<AppState>() {
                    state.launches.ease(false, 0); // nothing would take them out of efficiency mode later
                }
                window.app_handle().exit(0);
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_accent_color,
            get_backdrop,
            commands::epic_login_with_code,
            commands::account_add,
            commands::steam_signin_cancel,
            commands::itch_login,
            commands::game_needs_steam,
            commands::accounts_list,
            commands::account_remove,
            commands::library_refresh,
            commands::library_list,
            commands::downloads_enqueue,
            commands::downloads_pause,
            commands::downloads_resume,
            commands::downloads_cancel,
            commands::downloads_reorder,
            commands::downloads_list,
            commands::downloads_clear_done,
            commands::game_detail,
            commands::game_description,
            commands::display_modes,
            commands::perf_snapshot,
            commands::game_resolution_get,
            commands::game_resolution_set,
            commands::game_admin_get,
            commands::game_admin_set,
            commands::game_framegen_get,
            commands::game_framegen_set,
            commands::game_nvidia,
            commands::game_needs,
            commands::game_optimizer,
            commands::game_optimize,
            commands::nvidia_supported,
            commands::limiter_supported,
            commands::framegen_supported,
            commands::game_uninstall,
            commands::local_guess,
            commands::local_search,
            commands::local_add,
            commands::settings_get,
            commands::settings_set,
            commands::art_get,
            commands::art_clear_cache,
            commands::game_launch,
            commands::game_stop,
            commands::games_running,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
