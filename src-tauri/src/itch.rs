//! itch.io, through its documented API and a key the user makes on itch.io's own site.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::{games, Connection};
use crate::downloads::RateLimiter;
use crate::install::{archive, EngineEnv};
use crate::secrets::SecretStore;
use crate::store::{AccountStatus, GameKey, InstalledBuild, LaunchSpec, OwnedGame, ProgressSink, Store, StoreError, StoreId, VerifyReport};

pub fn refresh_key(account_id: &str) -> String {
    format!("itch/{account_id}/refresh_token")
}

const API: &str = "https://api.itch.io";
/// itch.io's download addresses stop working within about a minute.
const ADDRESS_FOR: Duration = Duration::from_secs(40);

pub struct ItchStore {
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    account_id: String,
    db: Arc<Mutex<Connection>>,
    limiter: Arc<RateLimiter>,
    api: String,
}

/// One file a game offers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Upload {
    id: u64,
    name: String,
    size: u64,
    build: String,
}

/// The Windows version of the game: 64-bit first, something WGL can unpack first, then the newest.
fn pick_upload(v: &Value) -> Option<Upload> {
    let uploads = v["uploads"].as_array()?;
    let best = uploads
        .iter()
        .filter(|u| !u["demo"].as_bool().unwrap_or(false) && matches!(u["type"].as_str(), None | Some("default")) && u["storage"] != "external")
        .filter_map(|u| {
            let name = u["filename"].as_str()?;
            let bits = match u["platforms"]["windows"].as_str() {
                Some("amd64") => 2,
                Some("all") => 1,
                Some(_) => 0,
                None if u["traits"].as_array().is_some_and(|t| t.iter().any(|t| t == "p_windows")) => 1,
                None => return None,
            };
            let lower = name.to_lowercase();
            Some(((lower.ends_with(".zip"), bits, u["updated_at"].as_str().unwrap_or("").to_string()), u, name))
        })
        .max_by(|a, b| a.0.cmp(&b.0))?;
    let (_, u, name) = best;
    let version = u["build_id"].as_u64().map(|b| b.to_string()).or_else(|| u["updated_at"].as_str().map(String::from)).unwrap_or_default();
    Some(Upload { id: u["id"].as_u64()?, name: name.into(), size: u["size"].as_u64()?, build: format!("{}-{version}", u["id"]) })
}

fn on_windows(game: &Value) -> bool {
    game["traits"].as_array().is_some_and(|t| t.iter().any(|t| t == "p_windows")) || game["platforms"]["windows"].is_string()
}

/// Asks the API with a key. `None` for the reply of a request that redirects.
async fn ask(http: &reqwest::Client, api: &str, key: &str, path: &str) -> Result<Value, StoreError> {
    let net = |e: reqwest::Error| StoreError::Network(e.without_url().to_string());
    let r = http.get(format!("{api}{path}")).bearer_auth(key).header("Accept", "application/vnd.itch.v2").send().await.map_err(net)?;
    let status = r.status();
    let read = r.json::<Value>().await;
    if status.is_success() && read.is_err() {
        return Err(StoreError::Network("itch.io's reply was cut short".into()));
    }
    let v = read.unwrap_or_default();
    let why = v["errors"].as_array().and_then(|e| e.first()?.as_str()).unwrap_or_default().to_string();
    if status == 401 || why.contains("api key") || why.contains("invalid key") {
        return Err(StoreError::AuthExpired);
    }
    match (status.is_success(), why.is_empty()) {
        (true, true) => Ok(v),
        (true, false) => Err(StoreError::Other(format!("itch.io: {why}"))),
        (false, _) => Err(StoreError::Network(format!("itch.io returned {status} {why}"))),
    }
}

/// Checks a key and says whose it is: `(account id, name)`.
pub async fn whose_key(http: &reqwest::Client, api: Option<&str>, key: &str) -> Result<(String, String), StoreError> {
    let v = ask(http, api.unwrap_or(API), key, "/profile").await?;
    let user = &v["user"];
    let id = user["id"].as_u64().ok_or_else(|| StoreError::Other("itch.io didn't say whose key this is".into()))?;
    let name = ["display_name", "username"].iter().filter_map(|k| user[k].as_str()).find(|n| !n.is_empty()).unwrap_or("itch.io account");
    Ok((id.to_string(), name.to_string()))
}

impl ItchStore {
    pub fn new(secrets: Arc<dyn SecretStore>, http: reqwest::Client, account_id: String, db: Arc<Mutex<Connection>>, limiter: Arc<RateLimiter>) -> ItchStore {
        ItchStore { secrets, http, account_id, db, limiter, api: API.into() }
    }

    fn key(&self) -> Result<String, StoreError> {
        self.secrets.get(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))?.ok_or(StoreError::AuthExpired)
    }

    async fn get(&self, path: &str) -> Result<Value, StoreError> {
        ask(&self.http, &self.api, &self.key()?, path).await
    }

    /// The game's download key, which its files are asked for with.
    async fn owned_key(&self, game: &GameKey) -> Result<u64, StoreError> {
        let v = self.get(&format!("/profile/owned-keys?game_ids={}", urlencoding::encode(&game.id))).await?;
        let mine = |k: &&Value| k["game_id"].as_u64().map(|i| i.to_string()).as_deref() == Some(&*game.id);
        v["owned_keys"].as_array().and_then(|a| a.iter().find(mine)?["id"].as_u64()).ok_or_else(|| StoreError::Other("This account doesn't have this game on itch.io".into()))
    }

    async fn upload(&self, game: &GameKey) -> Result<(Upload, u64), StoreError> {
        let key = self.owned_key(game).await?;
        let v = self.get(&format!("/games/{}/uploads?download_key_id={key}", urlencoding::encode(&game.id))).await?;
        Ok((pick_upload(&v).ok_or_else(|| StoreError::Other("itch.io has no Windows download for this game".into()))?, key))
    }
}

struct Address<'a> {
    store: &'a ItchStore,
    path: String,
    held: tokio::sync::Mutex<Option<(Instant, String)>>,
}

#[async_trait::async_trait]
impl archive::Addresses for Address<'_> {
    async fn address(&self, _: usize, again: bool) -> Result<String, StoreError> {
        let mut held = self.held.lock().await;
        if let Some((_, url)) = held.as_ref().filter(|(at, _)| !again && at.elapsed() < ADDRESS_FOR) {
            return Ok(url.clone());
        }
        // The key goes to itch.io only, never to the server it sends us on to.
        let net = |e: reqwest::Error| StoreError::Network(e.without_url().to_string());
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().map_err(net)?;
        let r = http.get(format!("{}{}", self.store.api, self.path)).bearer_auth(self.store.key()?).send().await.map_err(net)?;
        let url = r.headers().get("location").and_then(|l| l.to_str().ok()).filter(|l| l.starts_with("https://") || cfg!(test)).map(String::from);
        let url = url.ok_or_else(|| StoreError::Network(format!("itch.io gave no download address ({})", r.status())))?;
        *held = Some((Instant::now(), url.clone()));
        Ok(url)
    }
}

#[async_trait::async_trait]
impl Store for ItchStore {
    fn id(&self) -> StoreId {
        StoreId::Itch
    }

    fn account_id(&self) -> String {
        self.account_id.clone()
    }

    async fn status(&self) -> AccountStatus {
        if self.key().is_err() { AccountStatus::NeedsReauth } else { AccountStatus::Linked { display_name: "itch.io account".into() } }
    }

    async fn logout(&self) -> Result<(), StoreError> {
        self.secrets.delete(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        let mut out: Vec<OwnedGame> = Vec::new();
        for page in 1..=200 {
            let v = self.get(&format!("/profile/owned-keys?per_page=500&page={page}")).await?;
            // itch.io writes an empty list as {}. Anything else isn't an answer, and must not empty the library.
            let keys = match &v["owned_keys"] {
                Value::Array(keys) => keys.clone(),
                Value::Object(none) if none.is_empty() => Vec::new(),
                _ => return Err(StoreError::Network("itch.io's reply had no games in it".into())),
            };
            if keys.is_empty() {
                break;
            }
            for g in keys.iter().map(|k| &k["game"]).filter(|g| matches!(g["classification"].as_str(), None | Some("game")) && on_windows(g)) {
                let (Some(id), Some(title)) = (g["id"].as_u64(), g["title"].as_str()) else { continue };
                let key = GameKey { store: StoreId::Itch, id: id.to_string() };
                if out.iter().all(|o| o.key != key) {
                    out.push(OwnedGame { key, title: title.into(), art_url: g["cover_url"].as_str().map(String::from), install_size: None, third_party_launcher: None, prerequisites: vec![] });
                }
            }
        }
        Ok(out)
    }

    async fn install(&self, game: &GameKey, dir: &Path, progress: ProgressSink, cancel: CancellationToken) -> Result<InstalledBuild, StoreError> {
        let (upload, key) = self.upload(game).await?;
        let env = EngineEnv { limiter: &self.limiter, free_space: &crate::downloads::disk::RealFreeSpace, cache_cap: crate::install::DEFAULT_CACHE_CAP };
        let from = Address { store: self, path: format!("/uploads/{}/download?download_key_id={key}", upload.id), held: Default::default() };
        archive::install(&self.http, &from, &upload.name, upload.size, &upload.build, dir, progress, cancel, &env).await
    }

    async fn verify(&self, _: &GameKey, dir: &Path, _: ProgressSink, _: CancellationToken) -> Result<VerifyReport, StoreError> {
        let dir = dir.to_path_buf();
        tokio::task::spawn_blocking(move || archive::verify(&dir)).await.map_err(|e| StoreError::Other(e.to_string()))?
    }

    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError> {
        Ok(self.upload(game).await?.0.build)
    }

    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError> {
        let rows = games::list_by_store(&self.db.lock().unwrap(), "itch").unwrap_or_default();
        let title = rows.into_iter().find(|g| g.store_game_id == game.id).map(|g| g.title).unwrap_or_default();
        let exe = archive::find_program(dir, &title).ok_or_else(|| StoreError::Other("WGL couldn't find this game's program in its folder".into()))?;
        let cwd = exe.parent().unwrap_or(dir).to_path_buf();
        Ok(LaunchSpec { exe, args: Vec::new(), cwd })
    }

    async fn description(&self, game: &GameKey) -> Result<Option<String>, StoreError> {
        let v = self.get(&format!("/games/{}", urlencoding::encode(&game.id))).await?;
        Ok(v["game"]["short_text"].as_str().filter(|t| !t.is_empty()).map(String::from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use crate::secrets::MemorySecrets;
    use serde_json::json;
    use wiremock::matchers::{header, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn store(server: &MockServer) -> ItchStore {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set(&refresh_key("9"), "k3y").unwrap();
        ItchStore { secrets, http: reqwest::Client::new(), account_id: "9".into(), db: Arc::new(Mutex::new(open_in_memory().unwrap())), limiter: Arc::new(RateLimiter::new(None)), api: server.uri() }
    }

    fn game() -> GameKey {
        GameKey { store: StoreId::Itch, id: "7".into() }
    }

    #[test]
    fn picks_the_windows_file_wgl_can_unpack() {
        let up = |id: u64, name: &str, win: Value, at: &str| json!({"id": id, "filename": name, "size": 5, "type": "default", "storage": "hosted", "platforms": {"windows": win}, "updated_at": at});
        let mut demo = up(9, "demo.zip", json!("amd64"), "2030");
        demo["demo"] = json!(true);
        let mut music = up(8, "ost.zip", json!("all"), "2030");
        music["type"] = json!("soundtrack");
        let v = json!({"uploads": [up(1, "mac.zip", Value::Null, "2030"), up(2, "setup.exe", json!("amd64"), "2029"), up(3, "win32.zip", json!("386"), "2028"), up(4, "win64-old.zip", json!("amd64"), "2020"), up(5, "win64.zip", json!("amd64"), "2021"), demo, music]});
        assert_eq!(pick_upload(&v).unwrap(), Upload { id: 5, name: "win64.zip".into(), size: 5, build: "5-2021".into() });
        assert_eq!(pick_upload(&json!({"uploads": [up(1, "mac.zip", Value::Null, "2030")]})), None);
        let mut channel = up(6, "w.zip", json!("all"), "2021");
        channel["build_id"] = json!(42);
        assert_eq!(pick_upload(&json!({"uploads": [channel]})).unwrap().build, "6-42");
    }

    #[tokio::test]
    async fn a_key_says_whose_it_is_and_a_bad_one_means_sign_in_again() {
        let server = MockServer::start().await;
        Mock::given(path("/profile")).and(header("authorization", "Bearer good")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"user": {"id": 9, "username": "ed", "display_name": ""}}))).mount(&server).await;
        Mock::given(path("/profile")).respond_with(ResponseTemplate::new(400).set_body_json(json!({"errors": ["invalid key"]}))).with_priority(9).mount(&server).await;
        let http = reqwest::Client::new();
        assert_eq!(whose_key(&http, Some(&server.uri()), "good").await.unwrap(), ("9".into(), "ed".into()));
        assert_eq!(whose_key(&http, Some(&server.uri()), "bad").await, Err(StoreError::AuthExpired));
    }

    #[tokio::test]
    async fn the_library_is_windows_games_from_every_page() {
        let server = MockServer::start().await;
        let g = |id: u64, class: &str, traits: Value| json!({"id": id * 10, "game_id": id, "game": {"id": id, "title": format!("G{id}"), "classification": class, "traits": traits, "cover_url": "https://x/c.png"}});
        let page = |n: &str, keys: Value| Mock::given(path("/profile/owned-keys")).and(query_param("page", n)).respond_with(ResponseTemplate::new(200).set_body_json(json!({"owned_keys": keys})));
        page("1", json!([g(1, "game", json!(["p_windows"])), g(2, "game", json!(["p_osx"])), g(3, "book", json!(["p_windows"]))])).mount(&server).await;
        page("2", json!([g(4, "game", json!(["p_windows"])), g(1, "game", json!(["p_windows"]))])).mount(&server).await;
        page("3", json!([])).mount(&server).await;
        let lib = store(&server).fetch_library().await.unwrap();
        assert_eq!(lib.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(), ["G1", "G4"]);
    }

    #[tokio::test]
    async fn downloads_without_sending_the_key_on_and_starts_the_game() {
        let server = MockServer::start().await;
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        z.start_file("game.exe", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut z, b"MZ").unwrap();
        let body = z.finish().unwrap().into_inner();
        Mock::given(path("/profile/owned-keys")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"owned_keys": [{"id": 70, "game_id": 7}]}))).mount(&server).await;
        Mock::given(path("/games/7/uploads")).and(query_param("download_key_id", "70")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"uploads": [{"id": 5, "filename": "g.zip", "size": body.len(), "platforms": {"windows": "all"}, "updated_at": "x"}]}))).mount(&server).await;
        Mock::given(path("/uploads/5/download")).and(header("authorization", "Bearer k3y")).respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/cdn", server.uri()))).mount(&server).await;
        Mock::given(path("/cdn")).respond_with(ResponseTemplate::new(200).set_body_bytes(body)).mount(&server).await;
        let (s, dir) = (store(&server), tempfile::tempdir().unwrap());
        let built = s.install(&game(), dir.path(), tokio::sync::watch::channel(Default::default()).0, CancellationToken::new()).await.unwrap();
        assert_eq!(built.build, s.latest_build(&game()).await.unwrap());
        assert_eq!(s.launch_spec(&game(), dir.path()).await.unwrap().exe, dir.path().join("game.exe"));
        let cdn: Vec<_> = server.received_requests().await.unwrap().into_iter().filter(|r| r.url.path() == "/cdn").collect();
        assert!(!cdn.is_empty() && cdn.iter().all(|r| !r.headers.contains_key("authorization")));
    }

    #[tokio::test]
    async fn a_broken_reply_never_looks_like_an_empty_library() {
        let library = |body: &'static str| async move {
            let server = MockServer::start().await;
            Mock::given(path("/profile/owned-keys")).respond_with(ResponseTemplate::new(200).set_body_string(body)).mount(&server).await;
            store(&server).fetch_library().await
        };
        for broken in ["{\"owned_keys\": [{\"id\"", "<html>", "{}"] {
            assert!(matches!(library(broken).await, Err(StoreError::Network(_))), "{broken}");
        }
        // itch.io's server writes an empty list either way.
        assert_eq!(library("{\"owned_keys\": []}").await, Ok(vec![]));
        assert_eq!(library("{\"owned_keys\": {}}").await, Ok(vec![]));
    }
}
