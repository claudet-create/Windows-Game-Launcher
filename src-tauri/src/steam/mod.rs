//! Steam, without the Steam app: signing in, the library, downloads, and starting the games that
//! run on their own.

pub mod app;
pub mod drm;
pub mod session;
pub mod signin;
pub mod token;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use steamroom::depot::manifest::{DepotManifest, ManifestFile};
use steamroom::depot::{ChunkId, DepotKey};
use tokio_util::sync::CancellationToken;

use crate::db::{games, Connection};
use crate::downloads::RateLimiter;
use crate::install::engine::{self, ChunkFetcher, FileCheck, HashAlgo, Part, Plan, PlanFile};
use crate::secrets::SecretStore;
use crate::store::{AccountStatus, GameKey, InstalledBuild, LaunchSpec, OwnedGame, ProgressSink, Store, StoreError, StoreId, VerifyReport};
use app::{App, Launch};
use drm::Need;
use session::{Session, SteamApi};

pub fn refresh_key(account_id: &str) -> String {
    format!("steam/{account_id}/refresh_token")
}

/// Listed on a game's page; WGL doesn't install them.
const RUNTIMES: &str = "Microsoft runtimes (Visual C++, DirectX or .NET)";
/// Steam's file flag for a folder.
const FOLDER: u32 = 64;
/// Steam's file flags for settings the player may change (UserConfig, VersionedUserConfig).
const PLAYERS: u32 = 1 | 2;
/// How long a game's details are reused before asking Steam again.
const DETAILS_FOR: Duration = Duration::from_secs(600);

pub struct SteamStore {
    api: Arc<dyn SteamApi>,
    secrets: Arc<dyn SecretStore>,
    account_id: String,
    http: reqwest::Client,
    store_page: String,
    db: Arc<Mutex<Connection>>,
    limiter: Arc<RateLimiter>,
    details: Mutex<HashMap<u32, (Instant, App)>>,
}

/// One depot's files and the key to them.
type Files = (u32, DepotManifest, DepotKey);

/// Where a numbered piece of a [`Plan`] comes from.
struct Piece {
    depot: usize,
    id: ChunkId,
    size: u32,
    checksum: u32,
}

/// The files Windows needs, without folders and links.
fn files(m: &DepotManifest) -> impl Iterator<Item = &ManifestFile> {
    m.files.iter().filter(|f| f.flags & FOLDER == 0 && f.link_target.is_none())
}

/// Turns Steam's file lists into WGL's own plan. A file in two depots comes from the later one.
fn plan(build: &str, depots: &[Files]) -> Result<(Plan, Vec<Piece>), StoreError> {
    let mut pieces = Vec::new();
    let mut numbers: HashMap<(usize, ChunkId), usize> = HashMap::new();
    let mut by_path: HashMap<String, PlanFile> = HashMap::new();
    for (depot, (_, m, _)) in depots.iter().enumerate() {
        for f in files(m) {
            let mut chunks: Vec<_> = f.chunks.iter().collect();
            chunks.sort_by_key(|c| c.offset);
            if chunks.iter().map(|c| c.uncompressed_size as u64).sum::<u64>() != f.size {
                return Err(StoreError::Corrupt(format!("Steam's file list doesn't add up for {}", f.filename)));
            }
            let parts = chunks
                .iter()
                .map(|c| {
                    let chunk = *numbers.entry((depot, c.id.clone())).or_insert_with(|| {
                        pieces.push(Piece { depot, id: c.id.clone(), size: c.uncompressed_size, checksum: c.checksum });
                        pieces.len() - 1
                    });
                    Part { chunk, offset: 0, size: c.uncompressed_size as usize }
                })
                .collect();
            // A piece's id is the SHA-1 of its contents, so the pieces check the whole file.
            let check = FileCheck { algo: HashAlgo::Sha1, segments: chunks.iter().map(|c| (c.uncompressed_size as u64, c.id.0.to_vec())).collect() };
            let path = f.normalized_path();
            by_path.insert(path.to_lowercase(), PlanFile { path, size: f.size, check, parts, keep: f.flags & PLAYERS != 0 });
        }
    }
    let mut files: Vec<PlanFile> = by_path.into_values().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((Plan { build: build.into(), files }, pieces))
}

struct Fetcher<'a> {
    api: &'a dyn SteamApi,
    depots: &'a [Files],
    pieces: &'a [Piece],
}

#[async_trait::async_trait]
impl ChunkFetcher for Fetcher<'_> {
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        let p = &self.pieces[chunk];
        self.api.piece(self.depots[p.depot].0, &p.id).await
    }

    fn decode(&self, chunk: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        let p = &self.pieces[chunk];
        self.api.unpack(&raw, &self.depots[p.depot].2, p.size, p.checksum)
    }
}

impl SteamStore {
    pub fn new(secrets: Arc<dyn SecretStore>, http: reqwest::Client, account_id: String, db: Arc<Mutex<Connection>>, limiter: Arc<RateLimiter>) -> SteamStore {
        let api = Arc::new(Session::new(secrets.clone(), account_id.clone()));
        SteamStore { api, secrets, account_id, http, store_page: "https://store.steampowered.com".into(), db, limiter, details: Mutex::default() }
    }

    fn signed_in(&self) -> bool {
        self.secrets.get(&refresh_key(&self.account_id)).ok().flatten().is_some()
    }

    async fn app(&self, game: &GameKey) -> Result<App, StoreError> {
        let id: u32 = game.id.parse().map_err(|_| StoreError::Other(format!("not a Steam game: {}", game.id)))?;
        if let Some((_, app)) = self.details.lock().unwrap().get(&id).filter(|(at, _)| at.elapsed() < DETAILS_FOR) {
            return Ok(app.clone());
        }
        let app = self.api.apps(&[id]).await?.into_iter().find(|a| a.id == id).ok_or_else(|| StoreError::Other("Steam has no details for this game".into()))?;
        self.details.lock().unwrap().insert(id, (Instant::now(), app.clone()));
        Ok(app)
    }

    async fn depots(&self, app: &App) -> Result<Vec<Files>, StoreError> {
        if app.depots.is_empty() {
            return Err(StoreError::Other("Steam has no English Windows files for this game".into()));
        }
        let mut out = Vec::new();
        for d in &app.depots {
            let (m, key) = self.api.manifest(d).await?;
            out.push((d.id, m, key));
        }
        Ok(out)
    }

    fn extra(&self, game: &GameKey) -> Value {
        let rows = games::list_by_store(&self.db.lock().unwrap(), "steam").unwrap_or_default();
        rows.into_iter().find(|g| g.store_game_id == game.id).and_then(|g| serde_json::from_str(&g.extra_json?).ok()).unwrap_or(Value::Null)
    }

    /// Works out what the game's page should say, from its file lists and the start of its program,
    /// and remembers that and how to start it (so it starts offline too).
    async fn look_into(&self, game: &GameKey, app: &App, depots: &[Files]) -> Option<Need> {
        let exe = app.launch.as_ref().map(|l| l.exe.replace('\\', "/").trim_start_matches("./").to_lowercase());
        let program = depots.iter().find_map(|(id, m, key)| {
            let f = files(m).find(|f| Some(f.normalized_path().to_lowercase()) == exe)?;
            Some((*id, f.chunks.iter().min_by_key(|c| c.offset)?, key))
        });
        let mut wrapped = false;
        if let Some((depot, first, key)) = program {
            match self.api.piece(depot, &first.id).await.and_then(|raw| self.api.unpack(&raw, key, first.uncompressed_size, first.checksum)) {
                Ok(start) => wrapped = drm::is_wrapped(&start),
                Err(e) => tracing::warn!(game = %game, error = %e, "couldn't check for Steam's copy protection"),
            }
        }
        let names = || depots.iter().flat_map(|(_, m, _)| files(m)).map(|f| f.filename.as_str());
        let before = self.extra(game);
        let mut need = Need::of(wrapped, names());
        if need == Some(Need::Maybe) && before["build"] == app.build && before["needs_steam"] == "probably" {
            need = Some(Need::Probably);
        }
        let setup = names().any(|n| n.to_lowercase().ends_with("installscript.vdf"));
        let launch = app.launch.as_ref().map(|l| json!({ "exe": l.exe, "args": l.args, "dir": l.dir }));
        let extra = json!({
            "prerequisites": if app.runtimes { vec![RUNTIMES] } else { vec![] },
            "needs_steam": need, "setup_script": setup, "build": app.build, "launch": launch,
        });
        if let Err(e) = games::set_extra_json(&self.db.lock().unwrap(), "steam", &game.id, &extra.to_string()) {
            tracing::warn!(game = %game, error = %e, "couldn't save a Steam game's details");
        }
        need
    }
}

/// Notes how long a Steam game ran before it ended by itself, for the "needs the Steam app" mark.
/// Returns the mark if this changed it.
pub fn note_run(db: &Connection, game: &GameKey, ran: Duration) -> Option<Need> {
    let row = games::list_by_store(db, "steam").ok()?.into_iter().find(|g| g.store_game_id == game.id)?;
    let mut extra: Value = serde_json::from_str(&row.extra_json?).ok()?;
    let before: Need = serde_json::from_value(extra["needs_steam"].clone()).ok()?;
    let after = before.after_run(ran);
    extra["needs_steam"] = json!(after);
    (after != before && games::set_extra_json(db, "steam", &game.id, &extra.to_string()).is_ok()).then_some(after)
}

#[async_trait::async_trait]
impl Store for SteamStore {
    fn id(&self) -> StoreId {
        StoreId::Steam
    }

    fn account_id(&self) -> String {
        self.account_id.clone()
    }

    async fn status(&self) -> AccountStatus {
        if !self.signed_in() {
            return AccountStatus::NeedsReauth;
        }
        let rows = crate::db::accounts::list(&self.db.lock().unwrap()).unwrap_or_default();
        let name = rows.into_iter().find(|a| a.store == "steam" && a.account_id == self.account_id).map(|a| a.display_name);
        AccountStatus::Linked { display_name: name.unwrap_or_else(|| "Steam account".into()) }
    }

    async fn logout(&self) -> Result<(), StoreError> {
        // Forgetting it here must not wait long for Steam.
        let asked = tokio::time::timeout(Duration::from_secs(10), self.api.sign_out()).await;
        if !matches!(asked, Ok(Ok(()))) {
            tracing::warn!("Steam didn't confirm cancelling a sign-in; forgetting it here anyway");
        }
        self.secrets.delete(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        let owned = self.api.owned().await?;
        let ids: Vec<u32> = owned.iter().map(|o| o.id).collect();
        let apps = self.api.apps(&ids).await?;
        let names: HashMap<u32, String> = owned.into_iter().map(|o| (o.id, o.name)).collect();
        Ok(apps
            .into_iter()
            .filter(|a| a.playable_kind)
            .map(|a| OwnedGame {
                key: GameKey { store: StoreId::Steam, id: a.id.to_string() },
                title: names.get(&a.id).filter(|n| !n.is_empty()).cloned().unwrap_or(a.name),
                art_url: a.art,
                install_size: (a.size > 0).then_some(a.size),
                third_party_launcher: a.third_party,
                prerequisites: vec![],
            })
            .collect())
    }

    async fn install(&self, game: &GameKey, dir: &Path, progress: ProgressSink, cancel: CancellationToken) -> Result<InstalledBuild, StoreError> {
        let app = self.app(game).await?;
        let depots = self.depots(&app).await?;
        self.look_into(game, &app, &depots).await;
        let (plan, pieces) = plan(&app.build, &depots)?;
        let env = crate::install::EngineEnv { limiter: &self.limiter, free_space: &crate::downloads::disk::RealFreeSpace, cache_cap: crate::install::DEFAULT_CACHE_CAP };
        engine::install(&plan, dir, &Fetcher { api: &*self.api, depots: &depots, pieces: &pieces }, progress, cancel, &env).await
    }

    async fn verify(&self, game: &GameKey, dir: &Path, progress: ProgressSink, cancel: CancellationToken) -> Result<VerifyReport, StoreError> {
        let app = self.app(game).await?;
        let (plan, _) = plan(&app.build, &self.depots(&app).await?)?;
        let report = engine::verify(&plan, dir, progress, cancel).await?;
        if !report.ok {
            crate::install::journal::forget(dir, &report.bad_files)?;
        }
        Ok(report)
    }

    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError> {
        Ok(self.app(game).await?.build)
    }

    async fn needs_steam(&self, game: &GameKey) -> Result<Option<Need>, StoreError> {
        let app = self.app(game).await?;
        let depots = self.depots(&app).await?;
        Ok(self.look_into(game, &app, &depots).await)
    }

    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError> {
        let saved = self.extra(game)["launch"].clone();
        let text = |k: &str| saved[k].as_str().unwrap_or_default().to_string();
        let launch = match saved.is_object() {
            true => Launch { exe: text("exe"), args: text("args"), dir: text("dir") },
            false => self.app(game).await?.launch.ok_or_else(|| StoreError::Other("Steam doesn't say how to start this game on Windows".into()))?,
        };
        let exe = crate::install::paths::safe_join(dir, &launch.exe.replace('\\', "/"))?;
        let cwd = if launch.dir.is_empty() { dir.to_path_buf() } else { crate::install::paths::safe_join(dir, &launch.dir.replace('\\', "/"))? };
        Ok(LaunchSpec { exe, args: crate::install::split_command(&launch.args), cwd })
    }

    async fn description(&self, game: &GameKey) -> Result<Option<String>, StoreError> {
        let url = format!("{}/api/appdetails?appids={}&l=english&filters=basic", self.store_page, urlencoding::encode(&game.id));
        let net = |e: reqwest::Error| StoreError::Network(e.without_url().to_string());
        let v: Value = self.http.get(&url).send().await.and_then(|r| r.error_for_status()).map_err(net)?.json().await.map_err(net)?;
        let data = &v[&game.id]["data"];
        Ok(["about_the_game", "detailed_description", "short_description"].iter().filter_map(|k| data[k].as_str()).map(crate::store::text::html_to_text).find(|t| !t.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use crate::secrets::MemorySecrets;
    use app::Depot;
    use sha1::Digest;
    use steamroom::depot::manifest::ManifestChunk;

    /// A Steam that hands out plain, unpacked pieces.
    #[derive(Default)]
    struct FakeSteam {
        apps: Vec<App>,
        lists: HashMap<u32, DepotManifest>,
        pieces: HashMap<ChunkId, Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl SteamApi for FakeSteam {
        async fn owned(&self) -> Result<Vec<session::Owned>, StoreError> {
            Ok(self.apps.iter().map(|a| session::Owned { id: a.id, name: format!("{}!", a.name) }).collect())
        }
        async fn apps(&self, ids: &[u32]) -> Result<Vec<App>, StoreError> {
            Ok(self.apps.iter().filter(|a| ids.contains(&a.id)).cloned().collect())
        }
        async fn manifest(&self, d: &Depot) -> Result<(DepotManifest, DepotKey), StoreError> {
            Ok((self.lists[&d.id].clone(), DepotKey([0; 32])))
        }
        async fn piece(&self, _: u32, id: &ChunkId) -> Result<Vec<u8>, StoreError> {
            Ok(self.pieces[id].clone())
        }
        fn unpack(&self, raw: &[u8], _: &DepotKey, _: u32, _: u32) -> Result<Vec<u8>, StoreError> {
            Ok(raw.to_vec())
        }
        async fn sign_out(&self) -> Result<(), StoreError> {
            Err(StoreError::Network("offline".into()))
        }
    }

    impl FakeSteam {
        fn file(&mut self, depot: u32, name: &str, pieces: &[&[u8]]) {
            let mut f = ManifestFile::new(name.into(), pieces.iter().map(|p| p.len() as u64).sum());
            let mut at = 0;
            for p in pieces {
                let id = ChunkId(sha1::Sha1::digest(p).into());
                let mut c = ManifestChunk::new(id.clone(), 0, p.len() as u32);
                c.offset = Some(at);
                at += p.len() as u64;
                f.chunks.insert(0, c); // Steam doesn't promise an order
                self.pieces.insert(id, p.to_vec());
            }
            self.lists.entry(depot).or_insert_with(|| DepotManifest::new(vec![])).files.push(f);
        }

        fn folder(&mut self, depot: u32, name: &str) {
            let mut f = ManifestFile::new(name.into(), 0);
            f.flags = FOLDER;
            self.lists.entry(depot).or_insert_with(|| DepotManifest::new(vec![])).files.push(f);
        }
    }

    fn app(id: u32, name: &str, depots: &[u32]) -> App {
        App {
            id,
            name: name.into(),
            playable_kind: true,
            art: None,
            depots: depots.iter().map(|&d| Depot { id: d, app: id, manifest: 1 }).collect(),
            size: 10,
            build: "7".into(),
            launch: Some(Launch { exe: "bin\\game.exe".into(), args: "-a \"b c\"".into(), dir: "bin".into() }),
            third_party: None,
            runtimes: true,
        }
    }

    fn store(steam: FakeSteam) -> SteamStore {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set(&refresh_key("765"), "ed\ntoken").unwrap();
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        for a in &steam.apps {
            let row = games::GameRow { store: "steam".into(), store_game_id: a.id.to_string(), title: a.name.clone(), art_url: None, install_size: None, third_party: None, extra_json: None, owners: vec![] };
            games::upsert_many(&db.lock().unwrap(), &[row]).unwrap();
        }
        SteamStore { api: Arc::new(steam), secrets, account_id: "765".into(), http: reqwest::Client::new(), store_page: String::new(), db, limiter: Arc::new(RateLimiter::new(None)), details: Mutex::default() }
    }

    fn key(id: &str) -> GameKey {
        GameKey { store: StoreId::Steam, id: id.into() }
    }

    fn sink() -> ProgressSink {
        tokio::sync::watch::channel(Default::default()).0
    }

    #[tokio::test]
    async fn the_library_has_windows_games_under_the_accounts_own_names() {
        let mut mac = app(2, "Mac only", &[]);
        mac.playable_kind = false;
        let s = store(FakeSteam { apps: vec![app(1, "One", &[1]), mac], ..Default::default() });
        let lib = s.fetch_library().await.unwrap();
        assert_eq!(lib.iter().map(|g| (g.key.to_string(), g.title.as_str())).collect::<Vec<_>>(), [("steam:1".to_string(), "One!")]);
    }

    #[tokio::test]
    async fn installs_checks_repairs_and_starts_a_game() {
        let mut steam = FakeSteam { apps: vec![app(1, "One", &[10, 11])], ..Default::default() };
        steam.folder(10, "Bin");
        steam.file(10, "Bin\\Game.exe", &[b"MZ first ", b"second"]);
        steam.file(10, "data\\shared.bin", &[b"old"]);
        steam.file(10, "empty.txt", &[]);
        steam.file(11, "Data\\Shared.bin", &[b"new"]);
        steam.file(11, "steam_api64.dll", &[b"second"]);
        let s = store(steam);
        let dir = tempfile::tempdir().unwrap();
        let built = s.install(&key("1"), dir.path(), sink(), CancellationToken::new()).await.unwrap();
        assert_eq!(built.build, "7");
        let read = |p: &str| std::fs::read(dir.path().join(p)).unwrap();
        assert_eq!(read("Bin/Game.exe"), b"MZ first second", "pieces go in order");
        assert_eq!(read("data/shared.bin"), b"new", "the later depot wins");
        assert_eq!(read("empty.txt"), b"");

        assert!(s.verify(&key("1"), dir.path(), sink(), CancellationToken::new()).await.unwrap().ok);
        std::fs::write(dir.path().join("Bin/Game.exe"), b"MZ first secomd").unwrap();
        assert_eq!(s.verify(&key("1"), dir.path(), sink(), CancellationToken::new()).await.unwrap().bad_files, ["Bin/Game.exe"]);
        s.install(&key("1"), dir.path(), sink(), CancellationToken::new()).await.unwrap();
        assert_eq!(read("Bin/Game.exe"), b"MZ first second", "repaired");

        let spec = s.launch_spec(&key("1"), dir.path()).await.unwrap();
        assert!(spec.exe.is_file());
        assert_eq!((spec.args, spec.cwd), (vec!["-a".to_string(), "b c".into()], dir.path().join("bin")));
        assert_eq!(s.extra(&key("1"))["needs_steam"], "maybe", "it ships Steam's library");
    }

    #[tokio::test]
    async fn a_game_that_closes_straight_away_is_marked_and_a_long_run_clears_it() {
        let mut steam = FakeSteam { apps: vec![app(1, "One", &[10])], ..Default::default() };
        steam.file(10, "steam_api.dll", &[b"x"]);
        let s = store(steam);
        s.needs_steam(&key("1")).await.unwrap();
        let ran = |secs| note_run(&s.db.lock().unwrap(), &key("1"), Duration::from_secs(secs));
        assert_eq!(ran(40), None);
        assert_eq!(ran(3), Some(Need::Probably));
        assert_eq!(s.needs_steam(&key("1")).await.unwrap(), Some(Need::Probably), "checking the same version again keeps it");
        assert_eq!(ran(3), None);
        assert_eq!(ran(300), Some(Need::Maybe));
        assert_eq!(note_run(&s.db.lock().unwrap(), &key("2"), Duration::ZERO), None);
    }

    #[tokio::test]
    async fn copy_protection_is_found_before_downloading() {
        let mut exe = vec![0u8; 400];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3c] = 0x40;
        exe[0x40..0x44].copy_from_slice(b"PE\0\0");
        exe[0x46] = 1; // one section, and no optional header
        exe[0x58..0x5d].copy_from_slice(b".bind");
        let mut steam = FakeSteam { apps: vec![app(1, "One", &[10])], ..Default::default() };
        steam.file(10, "BIN/GAME.EXE", &[&exe, b"the rest"]);
        let s = store(steam);
        assert_eq!(s.needs_steam(&key("1")).await.unwrap(), Some(Need::Yes));
        assert_eq!(s.extra(&key("1"))["needs_steam"], "yes");
    }

    #[tokio::test]
    async fn a_file_list_that_doesnt_add_up_is_refused() {
        let mut steam = FakeSteam { apps: vec![app(1, "One", &[10])], ..Default::default() };
        steam.file(10, "a.bin", &[b"abc"]);
        steam.lists.get_mut(&10).unwrap().files[0].size = 99;
        let dir = tempfile::tempdir().unwrap();
        let r = store(steam).install(&key("1"), dir.path(), sink(), CancellationToken::new()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
    }

    #[tokio::test]
    async fn unlinking_forgets_the_sign_in_even_when_steam_cant_be_reached() {
        let s = store(FakeSteam::default());
        s.logout().await.unwrap();
        assert!(!s.signed_in());
        assert_eq!(s.status().await, AccountStatus::NeedsReauth);
    }

    #[tokio::test]
    async fn the_description_comes_from_the_public_store_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/api/appdetails"))
            .and(wiremock::matchers::query_param("appids", "1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({ "1": { "success": true, "data": { "about_the_game": "<p>Hi &amp; bye</p>" } } })))
            .mount(&server)
            .await;
        let mut s = store(FakeSteam::default());
        s.store_page = server.uri();
        assert_eq!(s.description(&key("1")).await.unwrap().as_deref(), Some("Hi & bye"));
    }

    #[tokio::test]
    #[ignore = "downloads 24 MB from the real Steam"]
    async fn downloads_a_real_depot_through_the_real_engine() {
        let mut s = store(FakeSteam::default());
        s.api = Arc::new(Session::new(Arc::new(MemorySecrets::default()), String::new()));
        let dir = tempfile::tempdir().unwrap();
        let t = Instant::now();
        let built = s.install(&key("1007"), dir.path(), sink(), CancellationToken::new()).await.unwrap();
        println!("{} bytes in {:.1} s", built.size, t.elapsed().as_secs_f32());
        assert!(dir.path().join("steamclient64.dll").is_file());
        assert!(s.verify(&key("1007"), dir.path(), sink(), CancellationToken::new()).await.unwrap().ok);
    }
}
