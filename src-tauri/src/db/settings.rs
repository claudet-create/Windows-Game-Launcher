use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::app::paths::default_install_root;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Light,
    Dark,
    Black,
    Slate,
    Forest,
    Plum,
    Sand,
    Mist,
    Blossom,
}

/// Fields a saved copy doesn't have yet get their default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub install_root: PathBuf,
    pub max_concurrent: u32,
    pub bandwidth_limit_kbps: Option<u32>,
    pub theme: Theme,
    /// Windows notifications for download changes (on unless turned off).
    pub notifications: bool,
    /// The mouse wheel glides instead of jumping.
    pub smooth_scrolling: bool,
    /// Things on WGL's pages move and fade instead of jumping.
    pub animations: bool,
    pub cover_size: CoverSize,
    /// Notice games that were started without WGL.
    pub notice_games: bool,
    pub minimize_on_play: bool,
    /// Downloads wait while a game runs.
    pub hold_downloads: bool,
    /// The performance overlay shown in games.
    pub overlay: OverlaySettings,
    /// WGL Upscaling and Frame Generation defaults (each game can follow them or choose its own).
    pub framegen: FramegenSettings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoverSize {
    Small,
    #[default]
    Medium,
    Large,
}

/// How many frames WGL shows for each real one. Dynamic picks the most that fit the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FgMode {
    #[default]
    Off,
    #[serde(rename = "x1.5")]
    X1_5,
    X2,
    X3,
    X4,
    Dynamic,
    /// One generated frame after every 2 to 4 real ones.
    Fidelity,
    /// Generated frames only where the game missed one.
    Hitch,
}

impl FgMode {
    pub const ALL: [FgMode; 8] = [FgMode::Off, FgMode::X1_5, FgMode::X2, FgMode::X3, FgMode::X4, FgMode::Dynamic, FgMode::Fidelity, FgMode::Hitch];

    pub fn parse(s: &str) -> Option<FgMode> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// The name it is saved under, and the helper's `--generate` value.
    pub fn as_str(self) -> &'static str {
        match self {
            FgMode::Off => "off",
            FgMode::X1_5 => "x1.5",
            FgMode::X2 => "x2",
            FgMode::X3 => "x3",
            FgMode::X4 => "x4",
            FgMode::Dynamic => "dynamic",
            FgMode::Fidelity => "fidelity",
            FgMode::Hitch => "hitch",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FramegenSettings {
    pub upscaling: bool,
    /// 0 (off) to 100.
    pub sharpness: u32,
    pub generation: FgMode,
    /// NVIDIA's own frame generation runs instead of WGL's where it can.
    pub nvidia: bool,
    /// Areas one frame hides are drawn from the frame that shows them.
    pub occlusion: bool,
    /// The search for movement widens when things move fast.
    pub adaptive: bool,
    /// Text that stays put is always taken from real frames.
    pub text_guard: bool,
    /// Games run in Windows' efficiency mode while the user is somewhere else.
    pub out_of_view: bool,
}

impl Default for FramegenSettings {
    fn default() -> Self {
        FramegenSettings { upscaling: false, sharpness: 50, generation: FgMode::Off, nvidia: true, occlusion: true, adaptive: true, text_guard: true, out_of_view: false }
    }
}

/// In-game overlay: whether it shows while a game runs, and which readings (in the UI's order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlaySettings {
    pub enabled: bool,
    pub items: Vec<String>,
    pub corner: Corner,
    /// Ctrl + Alt + P turns it on and off while a game runs.
    pub shortcut: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl OverlaySettings {
    /// Whether it shows the frame rate, which takes a helper to count.
    pub fn counts_frames(&self) -> bool {
        self.enabled && self.items.iter().any(|i| i == "fg_fps")
    }
}

impl Default for OverlaySettings {
    fn default() -> Self {
        OverlaySettings { enabled: false, items: ["cpu_usage", "gpu_usage", "gpu_temp", "vram", "ram", "fg_fps"].map(String::from).to_vec(), corner: Corner::TopLeft, shortcut: true }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            install_root: default_install_root(),
            max_concurrent: 1,
            bandwidth_limit_kbps: None,
            theme: Theme::System,
            notifications: true,
            smooth_scrolling: true,
            animations: true,
            cover_size: CoverSize::Medium,
            notice_games: true,
            minimize_on_play: false,
            hold_downloads: false,
            overlay: OverlaySettings::default(),
            framegen: FramegenSettings::default(),
        }
    }
}

const KEY: &str = "app_settings";

/// Missing or unreadable settings fall back to defaults rather than failing startup.
pub fn load(conn: &Connection) -> Settings {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![KEY], |r| r.get::<_, String>(0))
        .optional()
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

pub fn save(conn: &Connection, s: &Settings) -> rusqlite::Result<()> {
    let json = serde_json::to_string(s).expect("settings serialize");
    conn.execute(
        "INSERT INTO settings(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![KEY, json],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use std::path::PathBuf;

    #[test]
    fn load_on_empty_db_gives_defaults() {
        let conn = open_in_memory().unwrap();
        let s = load(&conn);
        assert_eq!(s.install_root, PathBuf::from(r"C:\Games\WGL"));
        assert_eq!(s.max_concurrent, 1);
        assert_eq!(s.bandwidth_limit_kbps, None);
        assert_eq!(s.theme, Theme::System);
    }

    #[test]
    fn notifications_default_on_even_for_settings_saved_before_they_existed() {
        let conn = open_in_memory().unwrap();
        assert!(load(&conn).notifications);
        conn.execute(
            "INSERT INTO settings(key, value) VALUES ('app_settings', ?1)",
            [r#"{"install_root":"D:\\G","max_concurrent":2,"bandwidth_limit_kbps":null,"theme":"dark"}"#],
        )
        .unwrap();
        let s = load(&conn);
        assert!(s.notifications);
        assert!(s.smooth_scrolling && s.animations && s.notice_games && !s.hold_downloads);
        assert_eq!(s.max_concurrent, 2);
    }

    #[test]
    fn overlay_is_off_by_default_with_the_usual_readings_even_for_old_settings() {
        let conn = open_in_memory().unwrap();
        assert_eq!(load(&conn).overlay, OverlaySettings::default());
        assert!(!load(&conn).overlay.enabled);
        assert_eq!(OverlaySettings::default().items, vec!["cpu_usage", "gpu_usage", "gpu_temp", "vram", "ram", "fg_fps"]);
        let shows = |enabled, item: &str| OverlaySettings { enabled, items: vec![item.into()], ..Default::default() }.counts_frames();
        assert_eq!((shows(true, "fg_fps"), shows(false, "fg_fps"), shows(true, "ram")), (true, false, false));
        conn.execute(
            "INSERT INTO settings(key, value) VALUES ('app_settings', ?1)",
            [r#"{"install_root":"D:\\G","max_concurrent":2,"bandwidth_limit_kbps":null,"theme":"dark","notifications":true}"#],
        )
        .unwrap();
        assert_eq!(load(&conn).overlay, OverlaySettings::default());
        assert_eq!(load(&conn).max_concurrent, 2);
    }

    #[test]
    fn framegen_defaults_off_at_50_even_for_old_settings() {
        let conn = open_in_memory().unwrap();
        assert_eq!(load(&conn).framegen, FramegenSettings { upscaling: false, sharpness: 50, generation: FgMode::Off, ..Default::default() });
        conn.execute(
            "INSERT INTO settings(key, value) VALUES ('app_settings', ?1)",
            [r#"{"install_root":"D:\\G","max_concurrent":2,"bandwidth_limit_kbps":null,"theme":"dark","notifications":true}"#],
        )
        .unwrap();
        assert_eq!(load(&conn).framegen, FramegenSettings { upscaling: false, sharpness: 50, generation: FgMode::Off, ..Default::default() });
    }

    #[test]
    fn framegen_saved_before_generation_existed_keeps_its_values() {
        let conn = open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO settings(key, value) VALUES ('app_settings', ?1)",
            [r#"{"install_root":"D:\\G","max_concurrent":2,"bandwidth_limit_kbps":null,"theme":"dark","framegen":{"upscaling":true,"sharpness":100}}"#],
        )
        .unwrap();
        assert_eq!(load(&conn).framegen, FramegenSettings { upscaling: true, sharpness: 100, generation: FgMode::Off, ..Default::default() });
    }

    #[test]
    fn every_mode_is_saved_and_passed_under_the_same_name() {
        for mode in FgMode::ALL {
            let json = format!("\"{}\"", mode.as_str());
            assert_eq!(serde_json::to_string(&mode).unwrap(), json);
            assert_eq!(serde_json::from_str::<FgMode>(&json).unwrap(), mode);
            assert_eq!(FgMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(FgMode::ALL.map(FgMode::as_str), ["off", "x1.5", "x2", "x3", "x4", "dynamic", "fidelity", "hitch"]);
        assert_eq!(FgMode::parse("x9"), None);
    }

    #[test]
    fn save_then_load_round_trips() {
        let conn = open_in_memory().unwrap();
        let s = Settings {
            install_root: PathBuf::from(r"D:\Spiele [alt]\WGL"),
            max_concurrent: 3,
            bandwidth_limit_kbps: Some(5000),
            theme: Theme::Dark,
            notifications: false,
            smooth_scrolling: false,
            overlay: OverlaySettings { enabled: true, items: vec!["time".into(), "cpu_temp".into()], corner: Corner::BottomRight, shortcut: false },
            animations: false,
            cover_size: CoverSize::Large,
            notice_games: false,
            minimize_on_play: true,
            hold_downloads: true,
            framegen: FramegenSettings { upscaling: true, sharpness: 80, generation: FgMode::X2, ..Default::default() },
        };
        save(&conn, &s).unwrap();
        assert_eq!(load(&conn), s);
    }
}
