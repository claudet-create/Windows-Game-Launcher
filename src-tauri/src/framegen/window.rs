//! Finding a game's main window among its processes' windows.

/// A top-level window: its handle, owning process and client size in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub w: i32,
    pub h: i32,
}

/// The largest window of the game's processes that is at least 640×360 (skips splash screens).
pub fn pick(wins: &[WinInfo], pids: &[u32]) -> Option<isize> {
    wins.iter()
        .filter(|w| pids.contains(&w.pid) && w.w >= 640 && w.h >= 360)
        .max_by_key(|w| w.w as i64 * w.h as i64)
        .map(|w| w.hwnd)
}

/// Visible, unowned, non-tool, non-cloaked top-level windows.
#[cfg(windows)]
pub fn game_windows() -> Vec<WinInfo> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let out = &mut *(l.0 as *mut Vec<WinInfo>);
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            let owned = GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid());
            if IsWindowVisible(h).as_bool() && !owned && ex & WS_EX_TOOLWINDOW.0 == 0 && cloaked == 0 {
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let mut r = RECT::default();
                if GetClientRect(h, &mut r).is_ok() {
                    out.push(WinInfo { hwnd: h.0 as isize, pid, w: r.right, h: r.bottom });
                }
            }
        }
        BOOL(1)
    }

    let mut out: Vec<WinInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

#[cfg(not(windows))]
pub fn game_windows() -> Vec<WinInfo> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(hwnd: isize, pid: u32, w: i32, h: i32) -> WinInfo {
        WinInfo { hwnd, pid, w, h }
    }

    #[test]
    fn pick_takes_the_largest_big_enough_window_of_the_game() {
        let wins = [w(1, 10, 400, 300), w(2, 11, 1280, 720), w(3, 99, 3840, 2160)];
        assert_eq!(pick(&wins, &[10, 11]), Some(2), "splash skipped, other process ignored");
        assert_eq!(pick(&[w(1, 10, 400, 300), w(4, 10, 639, 1000)], &[10]), None, "only small windows");
        assert_eq!(pick(&wins, &[]), None);
    }
}
