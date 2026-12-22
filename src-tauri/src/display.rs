//! Screen resolution: the modes the main display offers, and switching to one while a game runs.
//! The switch is temporary (CDS_FULLSCREEN): Windows' saved resolution is never changed.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    /// "1920x1080" (also accepts "1920 x 1080" and "×").
    pub fn parse(s: &str) -> Option<Resolution> {
        let s = s.trim().replace('×', "x");
        let (w, h) = s.split_once(['x', 'X'])?;
        let width: u32 = w.trim().parse().ok()?;
        let height: u32 = h.trim().parse().ok()?;
        (width > 0 && height > 0).then_some(Resolution { width, height })
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// The distinct sizes among `modes`, largest first, leaving out ones too small to play at (below 800x600).
pub fn usable_modes(modes: impl IntoIterator<Item = Resolution>) -> Vec<Resolution> {
    let mut out: Vec<Resolution> = Vec::new();
    for m in modes {
        if m.width >= 800 && m.height >= 600 && !out.contains(&m) {
            out.push(m);
        }
    }
    out.sort_by(|a, b| (b.width * b.height, b.width).cmp(&(a.width * a.height, a.width)));
    out
}

/// Switches the display and puts it back; a trait so launching can be tested without touching the screen.
pub trait DisplayControl: Send + Sync {
    fn apply(&self, res: Resolution) -> Result<(), String>;
    fn restore(&self);
}

/// The main display, through Windows.
pub struct SystemDisplay;

#[cfg(windows)]
mod win {
    use super::Resolution;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_FULLSCREEN, CDS_TYPE, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT,
        DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
    };

    fn devmode() -> DEVMODEW {
        DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() }
    }

    fn mode(n: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut dm = devmode();
        unsafe { EnumDisplaySettingsW(PCWSTR::null(), n, &mut dm) }.as_bool().then_some(dm)
    }

    pub fn all_modes() -> Vec<Resolution> {
        (0u32..)
            .map_while(|i| mode(ENUM_DISPLAY_SETTINGS_MODE(i)))
            .map(|dm| Resolution { width: dm.dmPelsWidth, height: dm.dmPelsHeight })
            .collect()
    }

    pub fn current() -> Option<Resolution> {
        mode(ENUM_CURRENT_SETTINGS).map(|dm| Resolution { width: dm.dmPelsWidth, height: dm.dmPelsHeight })
    }

    pub fn apply(res: Resolution) -> Result<(), String> {
        let mut dm = devmode();
        dm.dmPelsWidth = res.width;
        dm.dmPelsHeight = res.height;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
        let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), Some(&dm), None, CDS_FULLSCREEN, None) };
        if r == DISP_CHANGE_SUCCESSFUL { Ok(()) } else { Err(format!("Windows couldn't switch the screen to {res} (code {})", r.0)) }
    }

    /// Back to the resolution saved in Windows' settings.
    pub fn restore() {
        unsafe {
            ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
        }
    }
}

impl SystemDisplay {
    /// The sizes the main display can show, largest first.
    pub fn modes() -> Vec<Resolution> {
        #[cfg(windows)]
        return usable_modes(win::all_modes());
        #[cfg(not(windows))]
        Vec::new()
    }

    pub fn current() -> Option<Resolution> {
        #[cfg(windows)]
        return win::current();
        #[cfg(not(windows))]
        None
    }
}

impl DisplayControl for SystemDisplay {
    fn apply(&self, res: Resolution) -> Result<(), String> {
        #[cfg(windows)]
        return win::apply(res);
        #[cfg(not(windows))]
        Err(format!("can't switch to {res} on this system"))
    }

    fn restore(&self) {
        #[cfg(windows)]
        win::restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(width: u32, height: u32) -> Resolution {
        Resolution { width, height }
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!(Resolution::parse("1920x1080"), Some(r(1920, 1080)));
        assert_eq!(Resolution::parse(" 1280 x 720 "), Some(r(1280, 720)));
        assert_eq!(Resolution::parse("2560×1440"), Some(r(2560, 1440)));
        assert_eq!(r(1600, 900).to_string(), "1600x900");
    }

    #[test]
    fn rejects_junk() {
        for s in ["", "1920", "x1080", "0x0", "axb", "1920x1080x3", "-1x5"] {
            assert_eq!(Resolution::parse(s), None, "{s}");
        }
    }

    #[test]
    fn usable_modes_are_distinct_large_first_and_not_tiny() {
        let modes = [r(1920, 1080), r(1280, 720), r(1920, 1080), r(640, 480), r(2560, 1440), r(1280, 1024), r(800, 600)];
        assert_eq!(usable_modes(modes), vec![r(2560, 1440), r(1920, 1080), r(1280, 1024), r(1280, 720), r(800, 600)]);
    }
}
