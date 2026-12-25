//! Keeps an eye on the PC while WGL is open: which games are running, whether the user is in one,
//! and the performance panel's shortcut.

use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{sync_counting, sync_overlay, AppState, EVT_SETTINGS};
use crate::db::{installs, settings};
use crate::framegen::window::{game_windows, pick};
use crate::launch::process::Processes;
use crate::store::{GameKey, StoreId};

const LOOK_EVERY: Duration = Duration::from_secs(2);

/// Call once the app's state is in place.
pub fn start(app: AppHandle) {
    if let Err(e) = std::thread::Builder::new().name("watch".into()).spawn(move || run(&app)) {
        tracing::error!(error = %e, "couldn't start watching for games");
    }
}

fn run(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (mut processes, mut looked, mut listening) = (Processes::default(), None::<Instant>, false);
    loop {
        let now = settings::load(&state.db.lock().unwrap());
        if looked.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
            looked = Some(Instant::now());
            let rows = installs::list(&state.db.lock().unwrap()).unwrap_or_default();
            let games: Vec<(GameKey, String)> = rows.into_iter().filter_map(|r| Some((GameKey { store: StoreId::parse(&r.store)?, id: r.store_game_id }, r.path))).collect();
            let windows = game_windows();
            let big: Vec<u32> = windows.iter().map(|w| w.pid).filter(|p| pick(&windows, &[*p]).is_some()).collect();
            state.launches.notice(&processes.look(), &games, &big, now.notice_games);
        }
        let playing = !state.launches.running().is_empty();
        // Only while a game runs, so other programs keep the keys the rest of the time.
        let listen = playing && now.overlay.shortcut;
        if listen != listening {
            listening = shortcut::set(listen);
        }
        state.launches.ease(crate::framegen::OFFERED && now.framegen.out_of_view, shortcut::front_process());
        if shortcut::wait(if playing { Duration::from_millis(500) } else { LOOK_EVERY }) {
            let conn = state.db.lock().unwrap();
            let mut s = settings::load(&conn);
            s.overlay.enabled = !s.overlay.enabled;
            if let Err(e) = settings::save(&conn, &s) {
                tracing::warn!(error = %e, "couldn't save the performance panel's switch");
            }
            drop(conn);
            sync_overlay(app);
            sync_counting(app);
            let _ = app.emit(EVT_SETTINGS, ());
        }
    }
}

#[cfg(windows)]
mod shortcut {
    use super::Duration;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    const ID: i32 = 1;

    /// Starts or stops listening for Ctrl + Alt + P on this thread. Returns what was asked for even
    /// when another program has the keys, so it isn't tried again every time.
    pub fn set(on: bool) -> bool {
        unsafe {
            if !on {
                let _ = UnregisterHotKey(None, ID);
            } else if let Err(e) = RegisterHotKey(None, ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(b'P')) {
                tracing::warn!(error = %e, "another program uses Ctrl + Alt + P");
            }
        }
        on
    }

    /// Waits this long, or until the shortcut is pressed (true).
    pub fn wait(most: Duration) -> bool {
        unsafe {
            MsgWaitForMultipleObjects(None, false, most.as_millis() as u32, QS_HOTKEY);
            let mut msg = MSG::default();
            PeekMessageW(&mut msg, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool()
        }
    }

    /// The process whose window is in front (0 if there is none).
    pub fn front_process() -> u32 {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
        pid
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::System::Threading::GetCurrentThreadId;

        #[test]
        fn wakes_at_once_for_the_shortcut_and_otherwise_waits() {
            let t = std::time::Instant::now();
            assert!(!wait(Duration::from_millis(60)));
            assert!(t.elapsed() >= Duration::from_millis(50));
            unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_HOTKEY, WPARAM(ID as usize), LPARAM(0)) }.unwrap();
            assert!(wait(Duration::from_secs(5)));
            assert!(t.elapsed() < Duration::from_secs(4));
        }
    }
}

#[cfg(not(windows))]
mod shortcut {
    pub fn set(on: bool) -> bool {
        on
    }
    pub fn wait(most: super::Duration) -> bool {
        std::thread::sleep(most);
        false
    }
    pub fn front_process() -> u32 {
        0
    }
}
