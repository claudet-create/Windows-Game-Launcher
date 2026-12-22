//! What Steam says about one game: its Windows files, how it starts, its cover.

use steamroom::types::key_value::{KeyValue, KvValue};

use crate::store::StoreError;

/// Steam's shared runtimes (Visual C++, DirectX, .NET) live under this app.
const RUNTIMES: u32 = 228980;

/// One set of files and the version of it to download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Depot {
    pub id: u32,
    /// The app that gives access to it (some games share files with another).
    pub app: u32,
    pub manifest: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub exe: String,
    pub args: String,
    pub dir: String,
}

#[derive(Clone, Debug)]
pub struct App {
    pub id: u32,
    pub name: String,
    /// A game (or its demo) with a Windows version, and not some other program.
    pub playable_kind: bool,
    pub art: Option<String>,
    pub depots: Vec<Depot>,
    /// Bytes on disk.
    pub size: u64,
    pub build: String,
    pub launch: Option<Launch>,
    pub third_party: Option<String>,
    /// Needs some of Steam's shared runtimes.
    pub runtimes: bool,
}

/// The value at a path of names, ignoring upper and lower case as Steam does.
fn at<'a>(kv: &'a KeyValue, path: &[&str]) -> Option<&'a KeyValue> {
    path.iter().try_fold(kv, |kv, name| children(kv).into_iter().find(|c| c.key.eq_ignore_ascii_case(name)))
}

fn children(kv: &KeyValue) -> Vec<&KeyValue> {
    match &kv.value {
        KvValue::Children(map) => map.values().collect(),
        _ => Vec::new(),
    }
}

fn text<'a>(kv: &'a KeyValue, path: &[&str]) -> &'a str {
    at(kv, path).and_then(KeyValue::as_str).unwrap_or("")
}

fn for_windows(kv: &KeyValue) -> bool {
    let os = text(kv, &["config", "oslist"]);
    os.is_empty() || os.contains("windows")
}

fn launcher_of(exe: &str) -> Option<&'static str> {
    let (scheme, _) = exe.split_once("://")?;
    Some(match scheme.to_ascii_lowercase().as_str() {
        "link2ea" | "origin" | "origin2" => "EA app",
        "uplay" => "Ubisoft Connect",
        "com.epicgames.launcher" => "Epic Games Launcher",
        _ => "another launcher",
    })
}

/// Steam calls some programs a game or a demo (3DMark's demo, say), but their genres are all from its
/// software shelf: 50 to 60, from Accounting to Game Development. Free to Play (37) and Early Access
/// (70) can be on either.
fn is_software(genres: &[u32]) -> bool {
    let shelf = |g: &u32| (50..=60).contains(g);
    genres.iter().any(shelf) && genres.iter().all(|g| shelf(g) || matches!(g, 37 | 70))
}

impl App {
    /// Reads the app information Steam sends.
    pub fn parse(id: u32, data: &[u8]) -> Result<App, StoreError> {
        let raw = String::from_utf8_lossy(data);
        let kv = KeyValue::from_text(raw.trim_end_matches('\0')).map_err(|e| StoreError::Corrupt(format!("Steam's details for app {id}: {e}")))?;

        if !kv.key.eq_ignore_ascii_case("appinfo") {
            return Err(StoreError::Corrupt(format!("Steam sent no details for app {id}")));
        }
        let mut runtimes = false;
        let mut found: Vec<(Depot, u64, &str)> = Vec::new();
        for d in at(&kv, &["depots"]).map(children).unwrap_or_default() {
            let Ok(depot) = d.key.parse::<u32>() else { continue };
            let from = text(d, &["depotfromapp"]).parse::<u32>().ok();
            if from == Some(RUNTIMES) {
                runtimes |= for_windows(d);
                continue;
            }
            let language = text(d, &["config", "language"]);
            let wanted = for_windows(d) && (language.is_empty() || language == "english") && text(d, &["dlcappid"]).is_empty() && text(d, &["config", "lowviolence"]) != "1";
            // Written either as a number or as a block with sizes.
            let public = at(d, &["manifests", "public"]);
            let Some(manifest) = public.and_then(|p| p.as_str().or(at(p, &["gid"]).and_then(KeyValue::as_str))).and_then(|g| g.parse().ok()) else { continue };
            if wanted {
                let size = public.map(|p| text(p, &["size"])).and_then(|s| s.parse().ok()).unwrap_or(0);
                found.push((Depot { id: depot, app: from.unwrap_or(id), manifest }, size, text(d, &["config", "osarch"])));
            }
        }
        if found.iter().any(|(_, _, arch)| *arch == "64") {
            found.retain(|(_, _, arch)| *arch != "32");
        }
        found.sort_by_key(|(d, _, _)| d.id);

        let mut options: Vec<(u32, &KeyValue)> = at(&kv, &["config", "launch"]).map(children).unwrap_or_default().into_iter().filter_map(|l| Some((l.key.parse().ok()?, l))).collect();
        options.sort_by_key(|(n, _)| *n);
        let ways: Vec<&KeyValue> = options.into_iter().map(|(_, l)| l).filter(|l| {
            for_windows(l) && matches!(text(l, &["type"]), "" | "none" | "default") && text(l, &["config", "betakey"]).is_empty() && !text(l, &["executable"]).is_empty()
        }).collect();
        let launch = ways.iter().find(|l| text(l, &["config", "osarch"]) != "32").or(ways.first());
        let launch = launch.map(|l| Launch { exe: text(l, &["executable"]).into(), args: text(l, &["arguments"]).into(), dir: text(l, &["workingdir"]).into() });

        let picture = |kind: &[&str]| at(&kv, kind).and_then(|p| at(p, &["english"])).and_then(KeyValue::as_str);
        let art = picture(&["common", "library_assets_full", "library_capsule", "image"]).or_else(|| picture(&["common", "header_image"]));
        let os = text(&kv, &["common", "oslist"]);
        let kind = text(&kv, &["common", "type"]).to_ascii_lowercase();
        let genres: Vec<u32> = at(&kv, &["common", "genres"]).map(children).unwrap_or_default().into_iter().filter_map(|g| g.as_str()?.parse().ok()).collect();
        Ok(App {
            id,
            name: text(&kv, &["common", "name"]).into(),
            playable_kind: matches!(kind.as_str(), "game" | "demo" | "beta") && !is_software(&genres) && (os.is_empty() || os.contains("windows")),
            art: art.map(|a| format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{id}/{a}")),
            size: found.iter().map(|(_, size, _)| size).sum(),
            depots: found.into_iter().map(|(d, _, _)| d).collect(),
            build: text(&kv, &["depots", "branches", "public", "buildid"]).into(),
            third_party: launch.as_ref().and_then(|l| launcher_of(&l.exe)).map(String::from),
            launch,
            runtimes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: &str = r#"
"appinfo" { "appid" "383870"
  "common" { "name" "Firewatch" "type" "Game" "oslist" "windows,macos,linux"
    "library_assets_full" { "library_capsule" { "image" { "english" "library_600x900.jpg" } } }
    "header_image" { "english" "abc/header.jpg" } }
  "config" { "installdir" "Firewatch" "launch" {
    "0" { "executable" "mac.app" "config" { "oslist" "macos" } }
    "1" { "executable" "tools\\server.exe" "type" "server" }
    "2" { "executable" "bin\\fw.exe" "arguments" "-x \"a b\"" "workingdir" "bin" "config" { "oslist" "windows" } }
    "3" { "executable" "other.exe" } } }
  "depots" {
    "228990" { "config" { "oslist" "windows" } "depotfromapp" "228980" "sharedinstall" "1" }
    "100" { "manifests" { "public" { "gid" "11" "size" "1000" "download" "500" } } }
    "101" { "config" { "oslist" "windows" "osarch" "32" } "manifests" { "public" { "gid" "12" "size" "10" } } }
    "102" { "config" { "oslist" "windows" "osarch" "64" } "manifests" { "public" "13" } }
    "103" { "config" { "oslist" "macos" } "manifests" { "public" { "gid" "14" "size" "5" } } }
    "104" { "config" { "language" "french" } "manifests" { "public" { "gid" "15" "size" "5" } } }
    "105" { "config" { "language" "english" } "manifests" { "public" { "gid" "16" "size" "5" } } }
    "106" { "dlcappid" "999" "manifests" { "public" { "gid" "17" "size" "5" } } }
    "107" { "manifests" { "beta" { "gid" "18" "size" "5" } } }
    "108" { "depotfromapp" "220" "manifests" { "public" { "gid" "19" "size" "7" } } }
    "109" { "config" { "lowviolence" "1" } "manifests" { "public" { "gid" "20" "size" "7" } } }
    "branches" { "public" { "buildid" "777" } "beta" { "buildid" "778" } } } }"#;

    fn app(text: &str) -> App {
        App::parse(383870, text.as_bytes()).unwrap()
    }

    #[test]
    fn picks_the_files_an_english_64_bit_windows_pc_gets() {
        let a = app(GAME);
        assert_eq!(a.depots.iter().map(|d| (d.id, d.app, d.manifest)).collect::<Vec<_>>(), [(100, 383870, 11), (102, 383870, 13), (105, 383870, 16), (108, 220, 19)]);
        assert_eq!(a.size, 1000 + 5 + 7);
        assert_eq!(a.build, "777");
        assert!(a.runtimes);
    }

    #[test]
    fn keeps_32_bit_files_when_there_is_nothing_newer() {
        let a = app(&GAME.replace(r#""osarch" "64""#, r#""osarch" "32""#));
        assert_eq!(a.depots.iter().map(|d| d.id).collect::<Vec<_>>(), [100, 101, 102, 105, 108]);
    }

    #[test]
    fn takes_the_first_windows_way_to_play() {
        let l = app(GAME).launch.unwrap();
        assert_eq!((l.exe.as_str(), l.args.as_str(), l.dir.as_str()), ("bin\\fw.exe", "-x \"a b\"", "bin"));
    }

    #[test]
    fn a_game_started_by_another_launcher_says_which() {
        let with = |exe: &str| app(&GAME.replace("bin\\\\fw.exe", exe));
        assert_eq!(with("link2ea://launchgame/1").third_party.as_deref(), Some("EA app"));
        assert_eq!(with("uplay://launch/1").third_party.as_deref(), Some("Ubisoft Connect"));
        assert_eq!(app(GAME).third_party, None);
    }

    #[test]
    fn only_windows_games_belong_in_the_library() {
        assert!(app(GAME).playable_kind);
        assert!(!app(&GAME.replace("windows,macos,linux", "macos,linux")).playable_kind);
        assert!(!app(&GAME.replace(r#""type" "Game""#, r#""type" "Tool""#)).playable_kind);
        assert!(app(&GAME.replace(r#""type" "Game""#, r#""type" "demo""#)).playable_kind);
        assert!(!app(&GAME.replace(r#""type" "Game""#, r#""type" "Application""#)).playable_kind);
        let with = |genres: &str| app(&GAME.replace(r#""type" "Game""#, &format!(r#""type" "Demo" "genres" {{ {genres} }}"#))).playable_kind;
        assert!(!with(r#""0" "57""#), "3DMark's demo");
        assert!(!with(r#""0" "57" "1" "37""#), "a free program");
        assert!(with(r#""0" "23" "1" "28""#));
        assert!(with(r#""0" "54" "1" "28""#), "a simulation that teaches something is a game");
        assert!(app(&GAME.replace(r#""oslist" "windows,macos,linux""#, "")).playable_kind, "old games don't say");
    }

    #[test]
    fn the_cover_falls_back_to_the_header_picture() {
        let base = "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/383870/";
        assert_eq!(app(GAME).art.unwrap(), format!("{base}library_600x900.jpg"));
        assert_eq!(app(&GAME.replace("library_capsule", "library_hero")).art.unwrap(), format!("{base}abc/header.jpg"));
    }

    #[test]
    fn junk_is_an_error_not_a_crash() {
        assert!(App::parse(1, b"not vdf").is_err());
        assert!(App::parse(1, b"").is_err());
        assert_eq!(App::parse(1, br#""appinfo" { "appid" "1" }"#).unwrap().depots.len(), 0);
    }

    #[test]
    fn plays_a_32_bit_game_when_that_is_all_there_is() {
        let only = GAME.replace(r#""workingdir" "bin" "config" { "oslist" "windows" }"#, r#""workingdir" "bin" "config" { "oslist" "windows" "osarch" "32" }"#);
        assert_eq!(app(&only).launch.unwrap().exe, "other.exe", "a newer way comes first");
        assert_eq!(app(&only.replace(r#""3" { "executable" "other.exe" }"#, "")).launch.unwrap().exe, "bin\\fw.exe");
    }
}
