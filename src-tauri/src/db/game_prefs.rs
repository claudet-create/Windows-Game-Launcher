//! Per-game preferences, kept in the `settings` table under `launch_resolution:<store>:<id>`,
//! `framegen:<store>:<id>`, `run_as_admin:<store>:<id>`, `nvidia:<store>:<id>`, `optimized:<store>:<id>`
//! and `window:<store>:<id>`.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::settings::FgMode;
use crate::display::Resolution;
use crate::nvidia::Change;
use crate::store::GameKey;

fn resolution_key(game: &GameKey) -> String {
    format!("launch_resolution:{game}")
}

fn framegen_key(game: &GameKey) -> String {
    format!("framegen:{game}")
}

fn get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get::<_, String>(0)).optional().ok().flatten()
}

/// `None` deletes the row.
fn put(conn: &Connection, key: &str, value: Option<&str>) -> rusqlite::Result<()> {
    match value {
        Some(v) => conn.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, v],
        )?,
        None => conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?,
    };
    Ok(())
}

/// The resolution to switch the screen to while `game` runs, if one was chosen.
pub fn launch_resolution(conn: &Connection, game: &GameKey) -> Option<Resolution> {
    get(conn, &resolution_key(game)).and_then(|v| Resolution::parse(&v))
}

/// `None` clears it (the game starts at the current resolution).
pub fn set_launch_resolution(conn: &Connection, game: &GameKey, res: Option<Resolution>) -> rusqlite::Result<()> {
    put(conn, &resolution_key(game), res.map(|r| r.to_string()).as_deref())
}

/// Whether `game` starts as administrator.
pub fn run_as_admin(conn: &Connection, game: &GameKey) -> bool {
    get(conn, &format!("run_as_admin:{game}")).as_deref() == Some("on")
}

pub fn set_run_as_admin(conn: &Connection, game: &GameKey, on: bool) -> rusqlite::Result<()> {
    put(conn, &format!("run_as_admin:{game}"), on.then_some("on"))
}

/// What WGL changed in NVIDIA's settings for the game, so it can put it back.
pub fn nvidia(conn: &Connection, game: &GameKey) -> Vec<Change> {
    if let Some(v) = get(conn, &format!("nvidia:{game}")) {
        return serde_json::from_str(&v).unwrap_or_default();
    }
    // Before there was a limiter, only the programs Smooth Motion was turned on for were kept.
    let old: Vec<std::path::PathBuf> = get(conn, &format!("smooth_motion:{game}")).and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    old.into_iter().map(|program| Change { program, setting: crate::nvidia::SMOOTH_MOTION, before: None }).collect()
}

pub fn set_nvidia(conn: &Connection, game: &GameKey, changes: &[Change]) -> rusqlite::Result<()> {
    let json = serde_json::to_string(changes).expect("changes serialize");
    put(conn, &format!("nvidia:{game}"), (!changes.is_empty()).then_some(json.as_str()))?;
    put(conn, &format!("smooth_motion:{game}"), None)
}

/// What the optimizer changed in the game's settings files.
pub fn optimized(conn: &Connection, game: &GameKey) -> Option<crate::optimizer::Record> {
    get(conn, &format!("optimized:{game}")).and_then(|v| serde_json::from_str(&v).ok())
}

pub fn set_optimized(conn: &Connection, game: &GameKey, record: Option<&crate::optimizer::Record>) -> rusqlite::Result<()> {
    let json = record.map(|r| serde_json::to_string(r).expect("a record serializes"));
    put(conn, &format!("optimized:{game}"), json.as_deref())
}

/// The window size WGL set in the game's settings, for upscaling.
pub fn window(conn: &Connection, game: &GameKey) -> Option<crate::optimizer::Record> {
    get(conn, &format!("window:{game}")).and_then(|v| serde_json::from_str(&v).ok())
}

pub fn set_window(conn: &Connection, game: &GameKey, record: Option<&crate::optimizer::Record>) -> rusqlite::Result<()> {
    let json = record.map(|r| serde_json::to_string(r).expect("a record serializes"));
    put(conn, &format!("window:{game}"), json.as_deref())
}

/// The window WGL gives a game it upscales, where it can.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowSize {
    /// Two thirds of the screen each way.
    #[default]
    Quality,
    /// Half of it.
    Performance,
    /// The player sets it in the game.
    Own,
}

impl WindowSize {
    pub fn on(self, screen: Resolution) -> Option<Resolution> {
        let part = |n: u32| match self {
            WindowSize::Quality => Some(n * 2 / 3 / 2 * 2), // even, as some games need
            WindowSize::Performance => Some(n / 4 * 2),
            WindowSize::Own => None,
        };
        Some(Resolution { width: part(screen.width)?, height: part(screen.height)? })
    }
}

/// Follow the tab's setting, or always off / on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FgChoice {
    #[default]
    Default,
    Off,
    On,
}

/// A game's own upscaling and frame generation choices. `generation: None` follows the tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameFramegen {
    pub upscaling: FgChoice,
    pub generation: Option<FgMode>,
    /// Generated frames are drawn more carefully in the middle than at the edges.
    pub focus: bool,
    /// Frames per second to aim for with generated frames.
    pub target: Option<u32>,
    /// The most frames per second the game itself makes.
    pub limit: Option<u32>,
    pub window: WindowSize,
}

pub fn framegen(conn: &Connection, game: &GameKey) -> GameFramegen {
    match get(conn, &framegen_key(game)).as_deref() {
        // One choice used to cover both.
        Some("on") => GameFramegen { upscaling: FgChoice::On, ..Default::default() },
        Some("off") => GameFramegen { upscaling: FgChoice::Off, generation: Some(FgMode::Off), ..Default::default() },
        Some(json) => serde_json::from_str(json).unwrap_or_default(),
        None => GameFramegen::default(),
    }
}

pub fn set_framegen(conn: &Connection, game: &GameKey, choice: GameFramegen) -> rusqlite::Result<()> {
    let json = serde_json::to_string(&choice).expect("choices serialize");
    put(conn, &framegen_key(game), (choice != GameFramegen::default()).then_some(json.as_str()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn upscaled_games_get_part_of_the_screen() {
        let on = |size: WindowSize, width, height| size.on(Resolution { width, height }).map(|r| (r.width, r.height));
        assert_eq!(on(WindowSize::Quality, 3840, 2160), Some((2560, 1440)));
        assert_eq!(on(WindowSize::Quality, 2560, 1440), Some((1706, 960)));
        assert_eq!(on(WindowSize::Performance, 3840, 2160), Some((1920, 1080)));
        assert_eq!(on(WindowSize::Own, 3840, 2160), None);
    }

    #[test]
    fn remembers_what_it_changed_in_nvidias_settings() {
        let conn = open_in_memory().unwrap();
        assert!(nvidia(&conn, &g("1")).is_empty());
        let changes = [Change { program: r"C:\A\a.exe".into(), setting: 7, before: Some(60) }];
        set_nvidia(&conn, &g("1"), &changes).unwrap();
        assert_eq!((nvidia(&conn, &g("1")), nvidia(&conn, &g("2")).len()), (changes.to_vec(), 0));
        set_nvidia(&conn, &g("1"), &[]).unwrap();
        assert!(nvidia(&conn, &g("1")).is_empty());

        // Written by the version before: still known, so it can still be put back, once.
        put(&conn, &format!("smooth_motion:{}", g("3")), Some(r#"["C:\\A\\b.exe"]"#)).unwrap();
        assert_eq!(nvidia(&conn, &g("3")), [Change { program: r"C:\A\b.exe".into(), setting: crate::nvidia::SMOOTH_MOTION, before: None }]);
        set_nvidia(&conn, &g("3"), &[]).unwrap();
        assert!(nvidia(&conn, &g("3")).is_empty());
    }

    use super::*;
    use crate::db::open_in_memory;
    use crate::store::StoreId;

    fn g(id: &str) -> GameKey {
        GameKey { store: StoreId::Gog, id: id.into() }
    }

    #[test]
    fn none_until_set_then_round_trips_and_clears() {
        let conn = open_in_memory().unwrap();
        assert_eq!(launch_resolution(&conn, &g("1")), None);
        let r = Resolution { width: 1280, height: 720 };
        set_launch_resolution(&conn, &g("1"), Some(r)).unwrap();
        assert_eq!(launch_resolution(&conn, &g("1")), Some(r));
        assert_eq!(launch_resolution(&conn, &g("2")), None, "per game");
        set_launch_resolution(&conn, &g("1"), Some(Resolution { width: 1920, height: 1080 })).unwrap();
        assert_eq!(launch_resolution(&conn, &g("1")), Some(Resolution { width: 1920, height: 1080 }));
        set_launch_resolution(&conn, &g("1"), None).unwrap();
        assert_eq!(launch_resolution(&conn, &g("1")), None);
    }

    #[test]
    fn only_a_game_the_user_picked_runs_as_administrator() {
        let conn = open_in_memory().unwrap();
        assert!(!run_as_admin(&conn, &g("1")));
        set_run_as_admin(&conn, &g("1"), true).unwrap();
        assert!(run_as_admin(&conn, &g("1")));
        assert!(!run_as_admin(&conn, &g("2")), "per game");
        set_run_as_admin(&conn, &g("1"), false).unwrap();
        assert!(!run_as_admin(&conn, &g("1")));
    }

    #[test]
    fn framegen_choices_are_separate_round_trip_and_clear() {
        let conn = open_in_memory().unwrap();
        assert_eq!(framegen(&conn, &g("1")), GameFramegen::default());
        let chosen = GameFramegen { upscaling: FgChoice::Off, generation: Some(FgMode::X3), focus: true, target: Some(120), limit: Some(48), window: WindowSize::Own };
        set_framegen(&conn, &g("1"), chosen).unwrap();
        assert_eq!(framegen(&conn, &g("1")), chosen);
        assert_eq!(framegen(&conn, &g("2")), GameFramegen::default(), "per game");
        set_framegen(&conn, &g("1"), GameFramegen::default()).unwrap();
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM settings WHERE key LIKE 'framegen:%'", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn a_choice_saved_when_there_was_only_one_still_counts() {
        let conn = open_in_memory().unwrap();
        for (saved, want) in [
            ("on", GameFramegen { upscaling: FgChoice::On, ..Default::default() }),
            (r#"{"upscaling":"on","generation":null}"#, GameFramegen { upscaling: FgChoice::On, ..Default::default() }),
            ("off", GameFramegen { upscaling: FgChoice::Off, generation: Some(FgMode::Off), ..Default::default() }),
            ("banana", GameFramegen::default()),
        ] {
            conn.execute("INSERT OR REPLACE INTO settings(key, value) VALUES ('framegen:gog:1', ?1)", [saved]).unwrap();
            assert_eq!(framegen(&conn, &g("1")), want, "{saved}");
        }
    }

    #[test]
    fn a_junk_value_reads_as_none() {
        let conn = open_in_memory().unwrap();
        conn.execute("INSERT INTO settings(key, value) VALUES ('launch_resolution:gog:1', 'banana')", []).unwrap();
        assert_eq!(launch_resolution(&conn, &g("1")), None);
    }
}
