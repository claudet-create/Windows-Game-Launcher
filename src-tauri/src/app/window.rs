#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    Mica,
    Solid,
}

impl Backdrop {
    pub fn as_str(self) -> &'static str {
        match self {
            Backdrop::Mica => "mica",
            Backdrop::Solid => "solid",
        }
    }
}

/// Applies Mica on Windows 11. Anything else (Windows 10, failure) gets a solid background.
pub fn apply_backdrop(window: &tauri::WebviewWindow) -> Backdrop {
    #[cfg(windows)]
    {
        if window_vibrancy::apply_mica(window, None).is_ok() {
            return Backdrop::Mica;
        }
    }
    let _ = window;
    Backdrop::Solid
}
