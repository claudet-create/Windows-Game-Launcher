//! The in-game performance overlay: a small see-through window in a corner of the main screen
//! (the user picks which), above other windows, that clicks pass through. It shows while a game started from WGL is
//! running and the overlay is turned on.

use tauri::{AppHandle, Manager};

use crate::db::settings::Corner;

pub const LABEL: &str = "overlay";
const MARGIN: f64 = 12.0;
const WIDTH: f64 = 480.0;
const HEIGHT: f64 = 300.0;

/// Whether closing the window with this label should quit WGL. Only the main window: the hidden
/// overlay would otherwise keep WGL running invisibly after the user closed it.
pub fn quits_app(label: &str) -> bool {
    label == "main"
}

/// Shown only while it's turned on and at least one game is running.
pub fn should_show(enabled: bool, games_running: usize) -> bool {
    enabled && games_running > 0
}

/// Shows or hides the overlay to match `show`. Window work runs on the async runtime, never inside
/// the caller (which can be a plain command on the main thread, where creating a window deadlocks).
pub fn sync(app: &AppHandle, show: bool, corner: Corner) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = apply(&app, show, corner) {
            tracing::warn!(error = %e, "couldn't update the performance overlay");
        }
    });
}

/// Puts the overlay back above everything: WGL Upscaling's picture, and games that go fullscreen
/// the way Windows prefers. A game that takes the whole screen for itself still hides it.
pub fn raise(app: &AppHandle) {
    let Some(w) = app.get_webview_window(LABEL).filter(|w| w.is_visible().unwrap_or(false)) else { return };
    #[cfg(windows)]
    if let Ok(hwnd) = w.hwnd() {
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_TOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
        // Not set_always_on_top: turning it off and on again would make the overlay blink.
        let _ = unsafe { SetWindowPos(windows::Win32::Foundation::HWND(hwnd.0), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS) };
    }
}

/// Where the window goes on a screen at `pos` of `size`: `inner` big, `margin` from the edges.
fn place(pos: (i32, i32), size: (i32, i32), inner: (i32, i32), margin: i32, corner: Corner) -> (i32, i32) {
    let right = pos.0 + size.0 - inner.0 - margin;
    let bottom = pos.1 + size.1 - inner.1 - margin;
    let (left, top) = (pos.0 + margin, pos.1 + margin);
    match corner {
        Corner::TopLeft => (left, top),
        Corner::TopRight => (right, top),
        Corner::BottomLeft => (left, bottom),
        Corner::BottomRight => (right, bottom),
    }
}

fn apply(app: &AppHandle, show: bool, corner: Corner) -> tauri::Result<()> {
    let existing = app.get_webview_window(LABEL);
    if !show {
        if let Some(w) = existing {
            w.hide()?;
        }
        return Ok(());
    }
    let window = match existing {
        Some(w) => w,
        None => {
            // A game that goes fullscreen puts itself on top, so keep coming back. Not from the page's own
            // timer: that slows down while the window is covered.
            let again = app.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    raise(&again);
                }
            });
            tauri::WebviewWindowBuilder::new(app, LABEL, tauri::WebviewUrl::App("overlay.html".into()))
            .title("WGL overlay")
            .inner_size(WIDTH, HEIGHT)
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .visible(false)
            .build()?
        }
    };
    // The main screen may have changed since last time.
    if let Some(monitor) = window.primary_monitor()?.or(window.current_monitor()?) {
        let scale = monitor.scale_factor();
        let px = |v: f64| (v * scale) as i32;
        let (pos, size) = (monitor.position(), monitor.size());
        let (x, y) = place((pos.x, pos.y), (size.width as i32, size.height as i32), (px(WIDTH), px(HEIGHT)), px(MARGIN), corner);
        window.set_position(tauri::PhysicalPosition::new(x, y))?;
    }
    window.set_ignore_cursor_events(true)?;
    window.set_always_on_top(true)?;
    window.show()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::should_show;

    #[test]
    fn closing_the_main_window_quits_even_with_the_hidden_overlay_around() {
        assert!(super::quits_app("main"));
        assert!(!super::quits_app(super::LABEL), "the overlay closing doesn't quit WGL");
    }

    #[test]
    fn goes_to_the_chosen_corner_of_any_screen() {
        use super::{place, Corner::*};
        let at = |c| place((-1920, 100), (1920, 1080), (480, 300), 12, c);
        assert_eq!([TopLeft, TopRight, BottomLeft, BottomRight].map(at), [(-1908, 112), (-492, 112), (-1908, 868), (-492, 868)]);
    }

    #[test]
    fn shows_only_when_on_and_a_game_runs() {
        assert!(should_show(true, 1));
        assert!(should_show(true, 2));
        assert!(!should_show(true, 0));
        assert!(!should_show(false, 1));
    }
}
