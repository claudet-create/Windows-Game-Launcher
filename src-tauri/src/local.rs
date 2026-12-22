//! Games the user adds from their own PC. WGL looks up pictures and a description by name on
//! Steam's public store, and never changes or deletes the game's files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::db::{games, installs, Connection};
use crate::store::{AccountStatus, GameKey, InstalledBuild, LaunchSpec, OwnedGame, ProgressSink, Store, StoreError, StoreId, VerifyReport};

const BUILD: &str = "local";
const PICTURES: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

/// A game on Steam's store that may be the one being added.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Match {
    pub app: u32,
    pub name: String,
    pub image: Option<String>,
}

pub struct LocalGames {
    db: Arc<Mutex<Connection>>,
    http: reqwest::Client,
    /// Copies of pictures the user chose.
    art: PathBuf,
    store: String,
    pictures: String,
}

/// Turns "Celeste_v1.4.0.0" or "SuperMeatBoy" into a name to search for.
fn tidy(name: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in name.replace(['_', '.', '-'], " ").split_whitespace() {
        // CamelCase becomes words; a run of capitals (FEZ) stays together.
        let chars: Vec<char> = word.chars().collect();
        let mut part = String::new();
        for (i, c) in chars.iter().enumerate() {
            if i > 0 && c.is_uppercase() && chars[i - 1].is_lowercase() {
                words.push(std::mem::take(&mut part));
            }
            part.push(*c);
        }
        words.push(part);
    }
    let version = |w: &String| {
        let w = w.to_lowercase();
        w.strip_prefix('v').is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit())) || matches!(w.as_str(), "x64" | "x86" | "win64" | "win32" | "windows" | "64bit" | "32bit" | "shipping" | "setup")
    };
    let end = words.iter().position(version).filter(|i| *i > 0).unwrap_or(words.len());
    words[..end].join(" ")
}

/// The game's likely name: its folder's, skipping folders that only say how it was built.
pub fn guess_title(exe: &Path) -> String {
    let plain = ["bin", "binaries", "win64", "win32", "x64", "x86", "windows", "release", "build", "game", "games", "downloads", "desktop", "documents", "program files", "program files (x86)"];
    let folder = exe.ancestors().skip(1).filter_map(|p| p.file_name()?.to_str()).find(|n| !plain.contains(&n.to_lowercase().as_str()));
    let depth_ok = !exe.parent().and_then(|p| p.file_name()?.to_str()).is_some_and(|n| ["downloads", "desktop", "documents", "games"].contains(&n.to_lowercase().as_str()));
    let own = exe.file_stem().and_then(|n| n.to_str()).unwrap_or_default();
    tidy(folder.filter(|_| depth_ok).unwrap_or(own))
}

/// The file behind a `local-art:<id>.<ext>` address, or `None` if it isn't exactly that.
pub fn own_picture(art: &Path, url: &str) -> Option<PathBuf> {
    let name = url.strip_prefix("local-art:")?;
    let (id, ext) = name.split_once('.')?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && PICTURES.contains(&ext)).then(|| art.join(name))
}

fn other(e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(e.to_string())
}

impl LocalGames {
    pub fn new(db: Arc<Mutex<Connection>>, http: reqwest::Client, art: PathBuf) -> LocalGames {
        LocalGames { db, http, art, store: "https://store.steampowered.com".into(), pictures: "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps".into() }
    }

    async fn ask(&self, url: String) -> Result<Value, StoreError> {
        let net = |e: reqwest::Error| StoreError::Network(e.without_url().to_string());
        self.http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(net)?.json().await.map_err(net)
    }

    /// Games on Steam's store with a name like this one.
    pub async fn search(&self, name: &str) -> Result<Vec<Match>, StoreError> {
        if name.trim().is_empty() {
            return Ok(Vec::new());
        }
        let v = self.ask(format!("{}/api/storesearch/?term={}&l=english&cc=US", self.store, urlencoding::encode(name.trim()))).await?;
        let items = v["items"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter(|i| i["type"] == "app")
            .filter_map(|i| Some(Match { app: i["id"].as_u64()?.try_into().ok()?, name: i["name"].as_str()?.into(), image: i["tiny_image"].as_str().map(String::from) }))
            .collect())
    }

    /// Adds a game. `app` is the match on Steam's store to take the picture and description from;
    /// `picture` is the user's own, which wins.
    pub async fn add(&self, exe: &Path, title: &str, app: Option<u32>, picture: Option<&Path>) -> Result<GameKey, StoreError> {
        let title = title.trim();
        let ext = |p: &Path| p.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
        if title.is_empty() {
            return Err(other("Give the game a name"));
        }
        if ext(exe) != "exe" || !exe.is_file() {
            return Err(other("Choose the game's .exe file"));
        }
        let mut id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(other)?.as_millis() as u64;
        while installs::get(&self.db.lock().unwrap(), "local", &id.to_string()).map_err(other)?.is_some() {
            id += 1;
        }

        let (mut art_url, mut about) = (None, None);
        if let Some(app) = app {
            // Missing details never stop a game from being added.
            let details = self.ask(format!("{}/api/appdetails?appids={app}&l=english&filters=basic", self.store)).await.unwrap_or_default();
            let data = &details[app.to_string()]["data"];
            about = data["about_the_game"].as_str().map(crate::store::text::html_to_text).filter(|t| !t.is_empty());
            let cover = format!("{}/{app}/library_600x900.jpg", self.pictures);
            let has_cover = self.http.get(&cover).send().await.is_ok_and(|r| r.status().is_success());
            art_url = if has_cover { Some(cover) } else { data["header_image"].as_str().map(String::from) };
        }
        if let Some(p) = picture {
            let ext = ext(p);
            if !PICTURES.contains(&ext.as_str()) {
                return Err(other("Choose a PNG, JPG, WebP or GIF picture"));
            }
            std::fs::create_dir_all(&self.art).map_err(other)?;
            std::fs::copy(p, self.art.join(format!("{id}.{ext}"))).map_err(other)?;
            art_url = Some(format!("local-art:{id}.{ext}"));
        }

        let db = self.db.lock().unwrap();
        let row = games::GameRow {
            store: "local".into(),
            store_game_id: id.to_string(),
            title: title.into(),
            art_url,
            install_size: None,
            third_party: None,
            extra_json: Some(json!({ "about": about }).to_string()),
            owners: Vec::new(),
        };
        games::upsert_many(&db, &[row]).map_err(other)?;
        let installed = installs::InstallRow { store: "local".into(), store_game_id: id.to_string(), path: exe.to_string_lossy().into(), build: BUILD.into(), size: 0, account_id: None };
        installs::put(&db, &installed).map_err(other)?;
        Ok(GameKey { store: StoreId::Local, id: id.to_string() })
    }

    /// Takes a game off WGL's list. Its files stay exactly as they are.
    pub fn remove(&self, game: &GameKey) -> Result<(), String> {
        let db = self.db.lock().unwrap();
        let picture = games::list_by_store(&db, "local").unwrap_or_default().into_iter().find(|g| g.store_game_id == game.id).and_then(|g| own_picture(&self.art, &g.art_url?));
        installs::delete(&db, "local", &game.id).map_err(|e| e.to_string())?;
        games::delete(&db, "local", &game.id).map_err(|e| e.to_string())?;
        if let Some(p) = picture {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Store for LocalGames {
    fn id(&self) -> StoreId {
        StoreId::Local
    }

    fn account_id(&self) -> String {
        String::new()
    }

    async fn status(&self) -> AccountStatus {
        AccountStatus::NotLinked
    }

    async fn logout(&self) -> Result<(), StoreError> {
        Ok(())
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        Ok(Vec::new())
    }

    async fn install(&self, _: &GameKey, _: &Path, _: ProgressSink, _: CancellationToken) -> Result<InstalledBuild, StoreError> {
        Err(other("WGL can't download a game you added yourself"))
    }

    async fn verify(&self, _: &GameKey, _: &Path, _: ProgressSink, _: CancellationToken) -> Result<VerifyReport, StoreError> {
        Err(other("WGL can't check a game you added yourself"))
    }

    async fn latest_build(&self, _: &GameKey) -> Result<String, StoreError> {
        Ok(BUILD.into())
    }

    /// `dir` is the program itself: that is what a local game's install record holds.
    async fn launch_spec(&self, _: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError> {
        let cwd = dir.parent().ok_or_else(|| other("The game's folder is missing"))?;
        Ok(LaunchSpec { exe: dir.to_path_buf(), args: Vec::new(), cwd: cwd.to_path_buf() })
    }

    async fn description(&self, game: &GameKey) -> Result<Option<String>, StoreError> {
        let rows = games::list_by_store(&self.db.lock().unwrap(), "local").map_err(other)?;
        let extra: Value = rows.into_iter().find(|g| g.store_game_id == game.id).and_then(|g| serde_json::from_str(&g.extra_json?).ok()).unwrap_or_default();
        Ok(extra["about"].as_str().map(String::from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn guesses_a_name_from_where_the_game_is() {
        for (exe, name) in [
            (r"C:\Games\Hollow Knight\hollow_knight.exe", "Hollow Knight"),
            (r"D:\Games\Stray\Hk_project\Binaries\Win64\Stray-Win64-Shipping.exe", "Hk project"),
            (r"C:\Games\Celeste_v1.4.0.0\Celeste.exe", "Celeste"),
            (r"C:\Games\Portal.2.x64\bin\portal2.exe", "Portal 2"),
            (r"C:\Users\Ed\Downloads\SuperMeatBoy.exe", "Super Meat Boy"),
            (r"C:\doom.exe", "doom"),
            (r"C:\Games\FEZ\FEZ.exe", "FEZ"),
        ] {
            assert_eq!(guess_title(Path::new(exe)), name, "{exe}");
        }
    }

    fn rig(server: &MockServer) -> (LocalGames, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let games = LocalGames { db: Arc::new(Mutex::new(open_in_memory().unwrap())), http: reqwest::Client::new(), art: dir.path().join("art"), store: server.uri(), pictures: server.uri() };
        (games, dir)
    }

    fn game_file(dir: &tempfile::TempDir) -> PathBuf {
        let folder = dir.path().join("My Game [1]");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("save.dat"), b"precious").unwrap();
        std::fs::write(folder.join("game.exe"), b"MZ").unwrap();
        folder.join("game.exe")
    }

    #[tokio::test]
    async fn searches_steams_public_store() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/api/storesearch/")).and(query_param("term", "a & b"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [
                {"type": "app", "name": "A & B", "id": 5, "tiny_image": "https://x/5.jpg"}, {"type": "sub", "name": "Bundle", "id": 6}, {"type": "app", "id": 7}]})))
            .mount(&server).await;
        let (g, _dir) = rig(&server);
        assert_eq!(g.search(" a & b ").await.unwrap(), [Match { app: 5, name: "A & B".into(), image: Some("https://x/5.jpg".into()) }]);
        assert_eq!(g.search("  ").await.unwrap(), []);
    }

    #[tokio::test]
    async fn adds_a_game_with_steams_picture_and_description_then_starts_and_removes_it() {
        let server = MockServer::start().await;
        Mock::given(path("/5/library_600x900.jpg")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(path("/api/appdetails")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"5": {"data": {"about_the_game": "<b>Fun</b>", "header_image": "https://x/h.jpg"}}}))).mount(&server).await;
        let (g, dir) = rig(&server);
        let exe = game_file(&dir);
        let key = g.add(&exe, " My Game ", Some(5), None).await.unwrap();
        let row = &games::list_by_store(&g.db.lock().unwrap(), "local").unwrap()[0];
        assert_eq!((row.title.as_str(), row.art_url.clone().unwrap()), ("My Game", format!("{}/5/library_600x900.jpg", server.uri())));
        assert_eq!(g.description(&key).await.unwrap().as_deref(), Some("Fun"));

        let installed = installs::get(&g.db.lock().unwrap(), "local", &key.id).unwrap().unwrap();
        let spec = g.launch_spec(&key, Path::new(&installed.path)).await.unwrap();
        assert_eq!((spec.exe.clone(), spec.cwd), (exe.clone(), exe.parent().unwrap().to_path_buf()));

        g.remove(&key).unwrap();
        assert!(games::list_by_store(&g.db.lock().unwrap(), "local").unwrap().is_empty());
        assert!(installs::get(&g.db.lock().unwrap(), "local", &key.id).unwrap().is_none());
        assert_eq!(std::fs::read(exe.parent().unwrap().join("save.dat")).unwrap(), b"precious", "removing never touches files");
    }

    #[tokio::test]
    async fn uses_the_wide_picture_when_steam_has_no_cover_and_works_without_any_match() {
        let server = MockServer::start().await;
        Mock::given(path("/api/appdetails")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"5": {"data": {"header_image": "https://x/h.jpg"}}}))).mount(&server).await;
        let (g, dir) = rig(&server);
        let exe = game_file(&dir);
        g.add(&exe, "One", Some(5), None).await.unwrap();
        g.add(&exe, "Two", None, None).await.unwrap();
        let mut art: Vec<_> = games::list_by_store(&g.db.lock().unwrap(), "local").unwrap().into_iter().map(|r| (r.title, r.art_url)).collect();
        art.sort();
        assert_eq!(art, [("One".to_string(), Some("https://x/h.jpg".to_string())), ("Two".to_string(), None)]);
    }

    #[tokio::test]
    async fn keeps_its_own_copy_of_a_picture_you_choose() {
        let server = MockServer::start().await;
        let (g, dir) = rig(&server);
        let picture = dir.path().join("cover.PNG");
        std::fs::write(&picture, b"\x89PNG\r\n\x1a\nrest").unwrap();
        let key = g.add(&game_file(&dir), "One", None, Some(&picture)).await.unwrap();
        std::fs::remove_file(&picture).unwrap();
        let url = games::list_by_store(&g.db.lock().unwrap(), "local").unwrap()[0].art_url.clone().unwrap();
        assert_eq!(url, format!("local-art:{}.png", key.id));
        assert!(own_picture(&g.art, &url).unwrap().is_file());
        for bad in ["local-art:../secret.png", "local-art:1.exe", "local-art:", "https://x/1.png", r"local-art:C:\1.png"] {
            assert_eq!(own_picture(&g.art, bad), None, "{bad}");
        }
        g.remove(&key).unwrap();
        assert!(!own_picture(&g.art, &url).unwrap().exists());
    }

    #[tokio::test]
    async fn refuses_what_isnt_a_program_or_a_picture() {
        let server = MockServer::start().await;
        let (g, dir) = rig(&server);
        let exe = game_file(&dir);
        assert!(g.add(&exe.with_file_name("save.dat"), "x", None, None).await.is_err());
        assert!(g.add(&dir.path().join("gone.exe"), "x", None, None).await.is_err());
        assert!(g.add(&exe, "  ", None, None).await.is_err());
        assert!(g.add(&exe, "x", None, Some(&exe)).await.is_err());
        assert!(games::list_by_store(&g.db.lock().unwrap(), "local").unwrap().is_empty());
    }
}
