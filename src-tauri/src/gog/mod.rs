//! GOG: sign-in, library, account status and downloads (install, verify, update) of generation 2
//! builds, or generation 1 builds for games that have no generation 2 build.

pub mod auth;
pub mod builds;
pub mod engine;
pub mod launch;
pub mod library;
pub mod manifest;
#[cfg(test)]
pub mod testkit;
pub mod v1;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::Connection;
use crate::downloads::RateLimiter;
use crate::secrets::SecretStore;
use crate::store::{
    AccountStatus, GameKey, InstalledBuild, LaunchSpec, OwnedGame, ProgressSink, Store, StoreError, StoreId,
    VerifyReport,
};
use auth::{Grant, GogToken};

/// `gog/<account_id>/refresh_token`: where an account's refresh token lives.
pub fn refresh_key(account_id: &str) -> String {
    format!("gog/{account_id}/refresh_token")
}

/// Refresh the access token when less than this is left.
const EXPIRY_MARGIN: Duration = Duration::from_secs(600);

/// The language installed (with language-neutral `*` depots).
const INSTALL_LANGUAGE: &str = "en-US";

#[derive(Clone, Debug)]
pub struct GogEndpoints {
    pub auth: String,
    pub embed: String,
    pub library: String,
    pub gamesdb: String,
    pub api: String,
    pub content: String,
    pub cdn: String,
    /// Profile lookups (the fallback for the user name).
    pub users: String,
}

impl Default for GogEndpoints {
    fn default() -> Self {
        GogEndpoints {
            auth: "https://auth.gog.com".into(),
            embed: "https://embed.gog.com".into(),
            library: "https://galaxy-library.gog.com".into(),
            gamesdb: "https://gamesdb.gog.com".into(),
            api: "https://api.gog.com".into(),
            content: "https://content-system.gog.com".into(),
            cdn: "https://gog-cdn-fastly.gog.com".into(),
            users: "https://users.gog.com".into(),
        }
    }
}

impl GogEndpoints {
    /// Every service at one base URL (tests).
    pub fn all(base: &str) -> Self {
        let b = |_: &str| base.to_string();
        GogEndpoints {
            auth: b("auth"),
            embed: b("embed"),
            library: b("library"),
            gamesdb: b("gamesdb"),
            api: b("api"),
            content: b("content"),
            cdn: b("cdn"),
            users: b("users"),
        }
    }
}

struct Session {
    access_token: String,
    expires: Instant,
}

pub struct GogStore {
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    ep: GogEndpoints,
    session: tokio::sync::Mutex<Option<Session>>,
    db: Option<Arc<std::sync::Mutex<Connection>>>,
    limiter: Arc<RateLimiter>,
    /// Empty for a store that only signs in (it takes the id GOG reports).
    account_id: std::sync::Mutex<String>,
    token_name: std::sync::Mutex<Option<String>>,
    signed_out: std::sync::atomic::AtomicBool,
}

fn secret_err(e: crate::secrets::SecretError) -> StoreError {
    StoreError::Other(e.to_string())
}

fn net_err(e: reqwest::Error) -> StoreError {
    StoreError::Network(e.without_url().to_string())
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

impl GogStore {
    /// The store for one linked account. Pass an empty `account_id` for a sign-in-only store.
    pub fn new(secrets: Arc<dyn SecretStore>, http: reqwest::Client, account_id: String) -> Self {
        Self::with_endpoints(secrets, http, account_id, GogEndpoints::default())
    }

    pub fn with_endpoints(
        secrets: Arc<dyn SecretStore>,
        http: reqwest::Client,
        account_id: String,
        ep: GogEndpoints,
    ) -> Self {
        GogStore {
            secrets,
            http,
            ep,
            session: tokio::sync::Mutex::new(None),
            db: None,
            limiter: Arc::new(RateLimiter::new(None)),
            account_id: std::sync::Mutex::new(account_id),
            token_name: std::sync::Mutex::new(None),
            signed_out: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Lets the store read the account's name from the `accounts` table and record build details
    /// (prerequisites, build id) in the library cache.
    pub fn with_db(mut self, db: Arc<std::sync::Mutex<Connection>>) -> Self {
        self.db = Some(db);
        self
    }

    /// Shares the app-wide download speed limit.
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    fn current_id(&self) -> String {
        self.account_id.lock().unwrap().clone()
    }

    fn is_account(&self) -> bool {
        !self.current_id().is_empty() && !self.signed_out.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The account's name from the `accounts` table, else from the last sign-in, else a default.
    pub fn display_name(&self) -> String {
        let id = self.current_id();
        let from_db = self.db.as_ref().filter(|_| !id.is_empty()).and_then(|db| {
            crate::db::accounts::list(&db.lock().unwrap())
                .ok()?
                .into_iter()
                .find(|a| a.store == "gog" && a.account_id == id)
                .map(|a| a.display_name)
        });
        from_db
            .or_else(|| self.token_name.lock().unwrap().clone())
            .unwrap_or_else(|| "GOG account".into())
    }

    /// Saves the (rotating) refresh token under the account's id; returns the session to keep.
    fn persist_token(&self, t: GogToken) -> Result<Session, StoreError> {
        let current = self.current_id();
        let id = if current.is_empty() { t.user_id.clone() } else { current.clone() };
        if id.is_empty() {
            return Err(StoreError::Other("GOG didn't say which account signed in".into()));
        }
        self.secrets.set(&refresh_key(&id), &t.refresh_token).map_err(secret_err)?;
        if current.is_empty() {
            *self.account_id.lock().unwrap() = id;
        }
        self.signed_out.store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(Session { access_token: t.access_token, expires: Instant::now() + Duration::from_secs(t.expires_in) })
    }

    /// Exchanges the code from GOG's redirect for tokens, then looks up the user name.
    /// Returns `(account_id, display_name)`.
    pub async fn login_with_code(&self, code: &str) -> Result<(String, String), StoreError> {
        let t = auth::request_token(&self.http, &self.ep.auth, Grant::Code(code)).await?;
        let session = self.persist_token(t)?;
        let token = session.access_token.clone();
        *self.session.lock().await = Some(session);
        let id = self.current_id();
        let name = self.lookup_name(&token, &id).await;
        *self.token_name.lock().unwrap() = Some(name.clone());
        Ok((id, name))
    }

    /// `embed.gog.com/userData.json` (`username`), else `users.gog.com/users/<id>`, else a default.
    async fn lookup_name(&self, token: &str, id: &str) -> String {
        let name_of = |v: &Value| v.get("username").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string);
        for url in [
            format!("{}/userData.json", self.ep.embed),
            format!("{}/users/{}", self.ep.users, urlencoding::encode(id)),
        ] {
            let resp = self.http.get(&url).bearer_auth(token).send().await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    if let Some(n) = r.json::<Value>().await.ok().as_ref().and_then(name_of) {
                        return n;
                    }
                }
                Ok(r) => tracing::warn!(status = %r.status(), url = strip_query(&url), "GOG name lookup failed"),
                Err(e) => tracing::warn!(error = %e.without_url(), "GOG name lookup failed"),
            }
        }
        "GOG account".into()
    }

    /// The lock is held for the whole refresh: a second caller waits and reuses the new token
    /// instead of spending the same (rotating) refresh token twice.
    async fn access_token(&self) -> Result<String, StoreError> {
        let mut session = self.session.lock().await;
        if let Some(s) = session.as_ref() {
            if s.expires > Instant::now() + EXPIRY_MARGIN {
                return Ok(s.access_token.clone());
            }
        }
        *session = None;
        let Some(refresh) = self.secrets.get(&refresh_key(&self.current_id())).map_err(secret_err)? else {
            return Err(if self.is_account() { StoreError::AuthExpired } else { StoreError::NotLinked });
        };
        match auth::request_token(&self.http, &self.ep.auth, Grant::Refresh(&refresh)).await {
            Ok(t) => {
                let s = self.persist_token(t)?;
                let token = s.access_token.clone();
                *session = Some(s);
                Ok(token)
            }
            Err(StoreError::AuthExpired) => {
                // The account row stays, so it shows "Sign in again" rather than "Not linked".
                let _ = self.secrets.delete(&refresh_key(&self.current_id()));
                Err(StoreError::AuthExpired)
            }
            Err(e) => Err(e),
        }
    }

    /// `get_json_opt` where "nothing usable there" is an error too.
    async fn get_json(&self, url: &str, cert: Option<&str>) -> Result<Value, StoreError> {
        self.get_json_opt(url, cert)
            .await?
            .ok_or_else(|| StoreError::Other(format!("GOG had nothing usable at {}", strip_query(url))))
    }

    /// One game's details: gamesdb, then `api.gog.com/products/<id>` if gamesdb doesn't have it.
    /// `Ok(None)` is a permanent "not a game we can show"; `Err` is transient or an auth failure.
    async fn game_details(&self, ext: &str, cert: &str) -> Result<Option<OwnedGame>, StoreError> {
        let url = format!("{}/platforms/gog/external_releases/{}", self.ep.gamesdb, urlencoding::encode(ext));
        if let Some(meta) = self.get_json_opt(&url, Some(cert)).await? {
            return Ok(library::to_owned_game(ext, &meta));
        }
        let url = format!("{}/products/{}", self.ep.api, urlencoding::encode(ext));
        match self.get_json_opt(&url, None).await? {
            Some(product) => Ok(library::from_product(ext, &product)),
            None => {
                tracing::warn!(game = %ext, "GOG: no details found for a game; skipping it");
                Ok(None)
            }
        }
    }

    /// GET with the bearer token (and the library certificate, if given). On 401 the session is
    /// dropped and the call retried once. `Ok(None)` for 404/410 or a body that isn't JSON;
    /// 401/403 is `AuthExpired`; other failures are `Network`.
    async fn get_json_opt(&self, url: &str, cert: Option<&str>) -> Result<Option<Value>, StoreError> {
        for attempt in 0..2 {
            let token = self.access_token().await?;
            let mut req = self.http.get(url).bearer_auth(&token);
            if let Some(c) = cert {
                req = req.header("X-GOG-Library-Cert", c);
            }
            let resp = req.send().await.map_err(net_err)?;
            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                *self.session.lock().await = None;
                continue;
            }
            if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
                return Err(StoreError::AuthExpired);
            }
            if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(StoreError::Network(format!("GOG returned {status} for {}", strip_query(url))));
            }
            return match resp.json().await {
                Ok(v) => Ok(Some(v)),
                Err(e) => {
                    tracing::warn!(error = %e.without_url(), url = strip_query(url), "GOG response wasn't JSON");
                    Ok(None)
                }
            };
        }
        Err(StoreError::AuthExpired)
    }

    /// Every `gog` release in the account's galaxy library, as `(external_id, certificate)`.
    async fn releases(&self) -> Result<Vec<(String, String)>, StoreError> {
        let id = self.current_id();
        let mut out: Vec<(String, String)> = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..500 {
            let mut url = format!("{}/users/{}/releases", self.ep.library, urlencoding::encode(&id));
            if let Some(t) = &page_token {
                url.push_str(&format!("?page_token={}", urlencoding::encode(t)));
            }
            let v = self.get_json(&url, None).await?;
            for item in v.get("items").and_then(Value::as_array).into_iter().flatten() {
                if item.get("platform_id").and_then(Value::as_str) != Some("gog") {
                    continue;
                }
                let (Some(ext), Some(cert)) = (
                    item.get("external_id").and_then(Value::as_str),
                    item.get("certificate").and_then(Value::as_str),
                ) else {
                    continue;
                };
                if !out.iter().any(|(e, _)| e == ext) {
                    out.push((ext.to_string(), cert.to_string()));
                }
            }
            match v.get("next_page_token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                Some(next) if page_token.as_deref() != Some(next) => page_token = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(out)
    }

    /// A GET with no token (GOG's manifest CDN). 401/403 is `AuthExpired`; other failures are
    /// `Network`. The URL (it may carry a signature) never reaches the error. Manifests can be
    /// large, so there is no overall time limit, only a stall limit.
    async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, StoreError> {
        let stall = engine::STALL_TIMEOUT;
        let resp = engine::send_get(&self.http, url, stall, None).await.map_err(StoreError::Network)?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(StoreError::AuthExpired);
        }
        if !status.is_success() {
            return Err(StoreError::Network(format!("GOG returned {status} for a manifest")));
        }
        engine::read_body(resp, stall).await.map_err(StoreError::Network)
    }

    /// `fetch_bytes` over candidate URLs in order: the next one is tried after a network/5xx
    /// failure; `AuthExpired` ends it at once. The last failure is returned.
    async fn fetch_first(&self, urls: &[String]) -> Result<Vec<u8>, StoreError> {
        let mut last = StoreError::Network("GOG gave no manifest URL".into());
        for url in urls {
            match self.fetch_bytes(url).await {
                Ok(b) => return Ok(b),
                Err(StoreError::AuthExpired) => return Err(StoreError::AuthExpired),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// The game's public Windows build: generation 2 if it has one, else generation 1.
    async fn public_build(&self, game: &GameKey) -> Result<builds::BuildRef, StoreError> {
        for generation in [2, 1] {
            let url = format!(
                "{}/products/{}/os/windows/builds?generation={generation}&_version=2",
                self.ep.content,
                urlencoding::encode(&game.id)
            );
            if let Some(b) = builds::pick_build(&self.get_json(&url, None).await?, generation) {
                return Ok(b);
            }
        }
        Err(StoreError::Other("GOG has no Windows build of this game".into()))
    }

    /// Product ids the account owns (`embed.gog.com/user/data/games`).
    async fn owned_ids(&self) -> Result<HashSet<String>, StoreError> {
        let v = self.get_json(&format!("{}/user/data/games", self.ep.embed), None).await?;
        Ok(v.get("owned")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| builds::text(Some(x))).collect())
            .unwrap_or_default())
    }

    /// The public build and the files of its depots for this account: base game and owned DLC,
    /// English, 64-bit. Records prerequisites and the build id in the library cache.
    async fn build_files(&self, game: &GameKey) -> Result<(builds::BuildRef, BuildFiles), StoreError> {
        let build = self.public_build(game).await?;
        let files = match build.generation {
            2 => BuildFiles::V2(self.v2_files(game, &build).await?),
            1 => self.v1_files(game, &build).await?,
            g => return Err(StoreError::Other(format!("GOG sent a build in an unknown format ({g})"))),
        };
        Ok((build, files))
    }

    async fn v1_files(&self, game: &GameKey, build: &builds::BuildRef) -> Result<BuildFiles, StoreError> {
        let mut m = v1::parse_v1(&manifest::parse_zlib_json(&self.fetch_first(&build.links).await?)?)?;
        if m.product.is_empty() {
            m.product = game.id.clone();
        }
        let owned = self.owned_ids().await?;
        let depots = v1::select_depots(&m, &owned, INSTALL_LANGUAGE);
        if depots.is_empty() {
            return Err(StoreError::Other("GOG has no English Windows files for this game".into()));
        }
        let lists: Vec<Result<Vec<v1::V1File>, StoreError>> =
            futures::stream::iter(depots).map(|d| self.v1_depot_files(game, &build.links, d)).buffered(4).collect().await;
        let mut files = Vec::new();
        for list in lists {
            files.extend(list?);
        }
        self.record_build_info(game, &m.redist, &build.build_id);
        Ok(BuildFiles::V1 { timestamp: m.timestamp, files })
    }

    /// A depot manifest sits next to the product manifest: each of the build's manifest URLs
    /// (same order) with its last path segment replaced by the depot's manifest name.
    async fn v1_depot_files(&self, game: &GameKey, links: &[String], d: v1::V1Depot) -> Result<Vec<v1::V1File>, StoreError> {
        let urls: Vec<String> = links.iter().map(|l| v1::sibling_url(l, &d.manifest)).collect();
        let product = d.game_ids.first().map(String::as_str).unwrap_or(&game.id);
        v1::parse_v1_depot(&manifest::parse_zlib_json(&self.fetch_first(&urls).await?)?, product)
    }

    async fn v2_files(&self, game: &GameKey, build: &builds::BuildRef) -> Result<Vec<manifest::DepotFile>, StoreError> {
        let m = manifest::BuildManifest::parse(&manifest::parse_zlib_json(&self.fetch_first(&build.links).await?)?)?;
        let owned = self.owned_ids().await?;
        let (depots, redist) = manifest::select_depots(&m, &owned, INSTALL_LANGUAGE);
        if depots.is_empty() {
            return Err(StoreError::Other("GOG has no English Windows files for this game".into()));
        }
        let lists: Vec<Result<Vec<manifest::DepotFile>, StoreError>> =
            futures::stream::iter(depots).map(|d| self.depot_files(d)).buffered(4).collect().await;
        let mut files = Vec::new();
        for list in lists {
            files.extend(list?);
        }
        let mut prerequisites = redist;
        for dep in &m.dependencies {
            if !prerequisites.contains(dep) {
                prerequisites.push(dep.clone());
            }
        }
        self.record_build_info(game, &prerequisites, &build.build_id);
        Ok(files)
    }

    async fn depot_files(&self, d: manifest::DepotRef) -> Result<Vec<manifest::DepotFile>, StoreError> {
        let url = format!("{}/content-system/v2/meta/{}", self.ep.cdn, manifest::galaxy_path(&d.manifest_hash));
        manifest::parse_depot(&manifest::parse_zlib_json(&self.fetch_bytes(&url).await?)?, &d.product_id)
    }

    /// Saves what the library needs from a build (prerequisites, build id), as Epic's store does.
    fn record_build_info(&self, game: &GameKey, prerequisites: &[String], build_id: &str) {
        let Some(db) = &self.db else { return };
        let json = serde_json::json!({ "prerequisites": prerequisites, "build_id": build_id }).to_string();
        let _ = crate::db::games::set_extra_json(&db.lock().unwrap(), "gog", &game.id, &json);
    }

    /// `secure_link?<query>` for a product: its download endpoints.
    async fn secure_links_with(&self, product_id: &str, query: &str) -> Result<engine::SecureLinks, StoreError> {
        let url = format!("{}/products/{}/secure_link?{query}", self.ep.content, urlencoding::encode(product_id));
        let links = engine::SecureLinks::parse(&self.get_json(&url, None).await?);
        if links.urls.is_empty() {
            return Err(StoreError::Network("GOG gave no download servers".into()));
        }
        Ok(links)
    }
}

/// A build's files, in its generation's form.
enum BuildFiles {
    V2(Vec<manifest::DepotFile>),
    V1 { timestamp: String, files: Vec<v1::V1File> },
}

#[async_trait::async_trait]
impl engine::SecureLinkSource for GogStore {
    async fn secure_links(&self, product_id: &str) -> Result<engine::SecureLinks, StoreError> {
        self.secure_links_with(product_id, "_version=2&generation=2&path=/").await
    }
}

/// Generation 1 endpoints: the `main.bin` folder of one build (`/windows/<timestamp>/`).
struct V1Links<'a> {
    store: &'a GogStore,
    timestamp: String,
}

#[async_trait::async_trait]
impl engine::SecureLinkSource for V1Links<'_> {
    async fn secure_links(&self, product_id: &str) -> Result<engine::SecureLinks, StoreError> {
        let query = format!("_version=2&type=depot&path=/windows/{}/", urlencoding::encode(&self.timestamp));
        self.store.secure_links_with(product_id, &query).await
    }
}

#[async_trait::async_trait]
impl Store for GogStore {
    fn id(&self) -> StoreId {
        StoreId::Gog
    }

    fn account_id(&self) -> String {
        self.current_id()
    }

    async fn status(&self) -> AccountStatus {
        let has_refresh = self.secrets.get(&refresh_key(&self.current_id())).ok().flatten().is_some();
        if !has_refresh {
            return if self.is_account() { AccountStatus::NeedsReauth } else { AccountStatus::NotLinked };
        }
        match self.access_token().await {
            Err(StoreError::AuthExpired) => AccountStatus::NeedsReauth,
            Err(StoreError::NotLinked) => AccountStatus::NotLinked,
            // Offline still counts as linked.
            _ => AccountStatus::Linked { display_name: self.display_name() },
        }
    }

    async fn logout(&self) -> Result<(), StoreError> {
        self.session.lock().await.take();
        self.secrets.delete(&refresh_key(&self.current_id())).map_err(secret_err)?;
        self.signed_out.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        let releases = self.releases().await?;
        let results: Vec<Result<Option<OwnedGame>, StoreError>> = futures::stream::iter(releases)
            .map(|(ext, cert)| async move { self.game_details(&ext, &cert).await })
            .buffer_unordered(16)
            .collect()
            .await;
        // Any transient or auth failure fails the whole refresh, so the cached library stays.
        let mut games = Vec::new();
        for r in results {
            if let Some(g) = r? {
                games.push(g);
            }
        }
        Ok(games)
    }

    async fn install(
        &self,
        game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<InstalledBuild, StoreError> {
        let (build, files) = self.build_files(game).await?;
        let env = crate::install::EngineEnv {
            limiter: &self.limiter,
            free_space: &crate::downloads::disk::RealFreeSpace,
            cache_cap: crate::install::DEFAULT_CACHE_CAP,
        };
        match files {
            BuildFiles::V2(files) => {
                let source = engine::CdnChunkSource::new(self.http.clone(), self);
                engine::install(&files, &build.build_id, dir, &source, progress, cancel, &env).await
            }
            BuildFiles::V1 { timestamp, files } => {
                let links = V1Links { store: self, timestamp };
                let source = engine::CdnChunkSource::new(self.http.clone(), &links);
                v1::install_v1(&files, &build.build_id, dir, &source, progress, cancel, &env).await
            }
        }
    }

    /// Checks every file. Damaged files are dropped from the resume journal so the next
    /// install downloads them again.
    async fn verify(
        &self,
        game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<VerifyReport, StoreError> {
        let report = match self.build_files(game).await?.1 {
            BuildFiles::V2(files) => engine::verify(&files, dir, progress, cancel).await?,
            BuildFiles::V1 { files, .. } => v1::verify_v1(&files, dir, progress, cancel).await?,
        };
        if !report.ok {
            crate::install::journal::forget(dir, &report.bad_files)?;
        }
        Ok(report)
    }

    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError> {
        Ok(self.public_build(game).await?.build_id)
    }

    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError> {
        let info = launch::read_info(dir, &game.id)?;
        launch::spec_from_info(dir, &info)
    }

    /// From the public `api.gog.com/products/<id>?expand=description` (no sign-in needed).
    async fn description(&self, game: &GameKey) -> Result<Option<String>, StoreError> {
        let url = format!("{}/products/{}?expand=description", self.ep.api, urlencoding::encode(&game.id));
        let resp = self.http.get(&url).send().await.map_err(net_err)?;
        if !resp.status().is_success() {
            return Err(StoreError::Network(format!("GOG returned {} for a game description", resp.status())));
        }
        let v: Value = resp.json().await.map_err(net_err)?;
        let d = v.get("description");
        Ok(["full", "lead"]
            .iter()
            .filter_map(|k| d.and_then(|d| d.get(*k)).and_then(Value::as_str))
            .map(crate::store::text::html_to_text)
            .find(|t| !t.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{MemorySecrets, SecretStore};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fixture(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gog").join(name);
        std::fs::read_to_string(p).unwrap()
    }

    fn json(name: &str) -> serde_json::Value {
        serde_json::from_str(&fixture(name)).unwrap()
    }

    fn token_json(refresh: &str) -> serde_json::Value {
        serde_json::json!({
            "access_token": "gog-access", "expires_in": 3600, "refresh_token": refresh,
            "user_id": "5551234", "session_id": "s"
        })
    }

    fn store(server: &MockServer, secrets: Arc<MemorySecrets>, id: &str) -> GogStore {
        GogStore::with_endpoints(secrets, reqwest::Client::new(), id.into(), GogEndpoints::all(&server.uri()))
    }

    #[tokio::test]
    async fn login_with_code_sends_the_exchange_and_returns_id_and_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .and(query_param("client_id", auth::CLIENT_ID))
            .and(query_param("client_secret", auth::CLIENT_SECRET))
            .and(query_param("grant_type", "authorization_code"))
            .and(query_param("redirect_uri", auth::REDIRECT))
            .and(query_param("code", "abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-1")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/userData.json"))
            .and(header("authorization", "Bearer gog-access"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("userdata.json")))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        let s = store(&server, secrets.clone(), "");
        let (id, name) = s.login_with_code("abc").await.unwrap();
        assert_eq!((id.as_str(), name.as_str()), ("5551234", "ed_gog"));
        assert_eq!(s.account_id(), "5551234");
        assert_eq!(secrets.get("gog/5551234/refresh_token").unwrap().as_deref(), Some("refresh-1"));
        assert_eq!(s.status().await, AccountStatus::Linked { display_name: "ed_gog".into() });
    }

    #[tokio::test]
    async fn the_name_falls_back_to_the_users_profile() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-1")))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/userData.json")).respond_with(ResponseTemplate::new(500)).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/users/5551234"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("user_profile.json")))
            .mount(&server)
            .await;
        let s = store(&server, Arc::new(MemorySecrets::default()), "");
        assert_eq!(s.login_with_code("abc").await.unwrap().1, "ed_profile");
    }

    #[tokio::test]
    async fn a_rejected_code_is_auth_expired_and_stores_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/token")).respond_with(ResponseTemplate::new(400)).mount(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        let s = store(&server, secrets.clone(), "");
        assert_eq!(s.login_with_code("bad").await.unwrap_err(), StoreError::AuthExpired);
        assert_eq!(secrets.get("gog//refresh_token").unwrap(), None);
        assert_eq!(s.status().await, AccountStatus::NotLinked);
    }

    #[tokio::test]
    async fn refresh_is_rotated_and_a_rejected_refresh_needs_reauth() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .and(query_param("grant_type", "refresh_token"))
            .and(query_param("refresh_token", "refresh-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("gog/5551234/refresh_token", "refresh-1").unwrap();
        let s = store(&server, secrets.clone(), "5551234");
        assert!(matches!(s.status().await, AccountStatus::Linked { .. }));
        assert_eq!(secrets.get("gog/5551234/refresh_token").unwrap().as_deref(), Some("refresh-2"));

        // A second store (fresh session) whose refresh token GOG rejects.
        let server2 = MockServer::start().await;
        Mock::given(method("GET")).and(path("/token")).respond_with(ResponseTemplate::new(401)).mount(&server2).await;
        let s2 = store(&server2, secrets.clone(), "5551234");
        assert_eq!(s2.status().await, AccountStatus::NeedsReauth);
        assert_eq!(secrets.get("gog/5551234/refresh_token").unwrap(), None);
    }

    #[tokio::test]
    async fn a_network_failure_keeps_the_account_linked() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/token")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("gog/5551234/refresh_token", "refresh-1").unwrap();
        let s = store(&server, secrets, "5551234");
        assert!(matches!(s.status().await, AccountStatus::Linked { .. }));
    }

    #[tokio::test]
    async fn logout_removes_the_token() {
        let server = MockServer::start().await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("gog/5551234/refresh_token", "refresh-1").unwrap();
        let s = store(&server, secrets.clone(), "5551234");
        s.logout().await.unwrap();
        assert_eq!(secrets.get("gog/5551234/refresh_token").unwrap(), None);
        assert_eq!(s.status().await, AccountStatus::NotLinked);
    }

    async fn library_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/5551234/releases"))
            .and(wiremock::matchers::query_param_is_missing("page_token"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("releases_p1.json")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/5551234/releases"))
            .and(query_param("page_token", "tok2"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("releases_p2.json")))
            .mount(&server)
            .await;
        for id in ["1001", "1002", "1003", "1004"] {
            Mock::given(method("GET"))
                .and(path(format!("/platforms/gog/external_releases/{id}")))
                .and(header("X-GOG-Library-Cert", format!("cert-{id}").as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_string(fixture(&format!("gamesdb_{id}.json"))))
                .mount(&server)
                .await;
        }
        // A Steam release in the galaxy library must never be looked up.
        Mock::given(method("GET"))
            .and(path("/platforms/gog/external_releases/9999"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json("gamesdb_1001.json")))
            .expect(0)
            .mount(&server)
            .await;
        server
    }

    fn linked(server: &MockServer) -> GogStore {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("gog/5551234/refresh_token", "refresh-1").unwrap();
        store(server, secrets, "5551234")
    }

    #[tokio::test]
    async fn description_comes_from_products_as_plain_text() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/products/1207660064"))
            .and(query_param("expand", "description"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1207660064,
                "description": { "lead": "", "full": "<b>Hell</b> is an experiment&nbsp;you can't survive.<br><br>Run." }
            })))
            .mount(&server)
            .await;
        let s = linked(&server);
        let game = GameKey { store: StoreId::Gog, id: "1207660064".into() };
        assert_eq!(s.description(&game).await.unwrap().as_deref(), Some("Hell is an experiment you can't survive.\n\nRun."));
    }

    #[tokio::test]
    async fn no_description_is_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/products/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 1, "description": { "lead": "", "full": "" } })))
            .mount(&server)
            .await;
        let game = GameKey { store: StoreId::Gog, id: "1".into() };
        assert_eq!(linked(&server).description(&game).await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_library_merges_both_pages_and_skips_dlc_hidden_and_other_platforms() {
        let server = library_server().await;
        let mut games = linked(&server).fetch_library().await.unwrap();
        games.sort_by(|a, b| a.title.cmp(&b.title));
        let titles: Vec<_> = games.iter().map(|g| (g.key.to_string(), g.title.clone())).collect();
        assert_eq!(
            titles,
            vec![("gog:1001".to_string(), "Alpha Quest".to_string()), ("gog:1004".to_string(), "Beta Racer".to_string())]
        );
        assert_eq!(games[0].art_url.as_deref(), Some("https://images.gog-statics.com/aaa.jpg"));
    }

    /// A server with a token endpoint and a library of games 1001 and 1004 (details not mounted).
    async fn two_game_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/5551234/releases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [
                    {"platform_id": "gog", "external_id": "1001", "certificate": "c1"},
                    {"platform_id": "gog", "external_id": "1004", "certificate": "c4"}
                ]
            })))
            .mount(&server)
            .await;
        server
    }

    async fn mount_status(server: &MockServer, p: &str, status: u16) {
        Mock::given(method("GET")).and(path(p)).respond_with(ResponseTemplate::new(status)).mount(server).await;
    }

    async fn mount_1004(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/platforms/gog/external_releases/1004"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("gamesdb_1004.json")))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_missing_game_with_no_fallback_is_skipped_and_the_rest_kept() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 404).await;
        mount_status(&server, "/products/1001", 404).await;
        mount_1004(&server).await;
        let games = linked(&server).fetch_library().await.unwrap();
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].title, "Beta Racer");
    }

    #[tokio::test]
    async fn a_game_gamesdb_does_not_know_comes_from_the_products_fallback() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 404).await;
        Mock::given(method("GET"))
            .and(path("/products/1001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1001, "title": "Alpha Quest", "game_type": "game",
                "images": { "logo2x": "//images.gog-statics.com/zzz_glx_logo_2x.jpg" }
            })))
            .mount(&server)
            .await;
        mount_1004(&server).await;
        let mut games = linked(&server).fetch_library().await.unwrap();
        games.sort_by(|a, b| a.title.cmp(&b.title));
        assert_eq!(games.len(), 2);
        assert_eq!(games[0].title, "Alpha Quest");
        assert_eq!(games[0].key.to_string(), "gog:1001");
        assert_eq!(games[0].art_url.as_deref(), Some("https://images.gog-statics.com/zzz_glx_logo_2x.jpg"));
    }

    #[tokio::test]
    async fn a_dlc_from_the_products_fallback_is_skipped() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 404).await;
        Mock::given(method("GET"))
            .and(path("/products/1001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1001, "title": "Some DLC", "game_type": "dlc"
            })))
            .mount(&server)
            .await;
        mount_1004(&server).await;
        let games = linked(&server).fetch_library().await.unwrap();
        assert_eq!(games.len(), 1);
    }

    #[tokio::test]
    async fn a_transient_failure_on_the_fallback_fails_the_library() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 404).await;
        mount_status(&server, "/products/1001", 503).await;
        mount_1004(&server).await;
        assert!(matches!(linked(&server).fetch_library().await.unwrap_err(), StoreError::Network(_)));
    }

    #[tokio::test]
    async fn gamesdb_being_down_is_a_network_error_not_an_empty_library() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 500).await;
        mount_status(&server, "/platforms/gog/external_releases/1004", 500).await;
        assert!(matches!(linked(&server).fetch_library().await.unwrap_err(), StoreError::Network(_)));
    }

    #[tokio::test]
    async fn rate_limiting_on_one_game_fails_the_library() {
        let server = two_game_server().await;
        mount_status(&server, "/platforms/gog/external_releases/1001", 429).await;
        mount_1004(&server).await;
        assert!(matches!(linked(&server).fetch_library().await.unwrap_err(), StoreError::Network(_)));
    }

    #[tokio::test]
    async fn a_rejected_details_call_is_auth_expired() {
        for status in [401u16, 403] {
            let server = two_game_server().await;
            mount_status(&server, "/platforms/gog/external_releases/1001", status).await;
            mount_1004(&server).await;
            assert_eq!(linked(&server).fetch_library().await.unwrap_err(), StoreError::AuthExpired, "status {status}");
        }
    }

    #[tokio::test]
    async fn bad_json_from_the_token_endpoint_does_not_leak_secrets() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/token")).respond_with(ResponseTemplate::new(200).set_body_string("not json")).mount(&server).await;
        let s = store(&server, Arc::new(MemorySecrets::default()), "");
        let err = s.login_with_code("super-secret-code").await.unwrap_err().to_string();
        assert!(!err.contains("super-secret-code") && !err.contains(auth::CLIENT_SECRET), "{err}");
    }

    #[tokio::test]
    async fn bad_json_from_a_data_call_does_not_leak_the_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/users/5551234/releases")).respond_with(ResponseTemplate::new(200).set_body_string("nope")).mount(&server).await;
        let err = linked(&server).fetch_library().await.unwrap_err().to_string();
        assert!(!err.contains('?') && !err.contains("access_token"), "{err}");
    }

    #[tokio::test]
    async fn an_expired_refresh_fails_the_library_with_auth_expired() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/token")).respond_with(ResponseTemplate::new(400)).mount(&server).await;
        assert_eq!(linked(&server).fetch_library().await.unwrap_err(), StoreError::AuthExpired);
    }

    #[tokio::test]
    async fn launch_spec_reads_the_base_games_info_file() {
        let server = MockServer::start().await;
        let s = linked(&server);
        let key = GameKey { store: StoreId::Gog, id: "1".into() };
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("g.exe"), b"x").unwrap();
        std::fs::write(tmp.path().join("dlc.exe"), b"x").unwrap();
        std::fs::write(
            tmp.path().join("goggame-1.info"),
            r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"g.exe","arguments":"-a"}]}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("goggame-0.info"),
            r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"dlc.exe"}]}"#,
        )
        .unwrap();
        let spec = s.launch_spec(&key, tmp.path()).await.unwrap();
        assert_eq!(spec.exe, tmp.path().join("g.exe"));
        assert_eq!(spec.args, vec!["-a"]);
        let empty = tempfile::tempdir().unwrap();
        let err = s.launch_spec(&key, empty.path()).await.unwrap_err();
        assert_eq!(err, StoreError::Other("Game files are missing. Try Verify.".into()));
    }

    // --- Downloads (generation 2) ---

    const STORE_PATH: &str = "/token=nva=1700000000~token=tok/content-system/v2/store";

    async fn mount_bytes(server: &MockServer, p: &str, body: Vec<u8>) {
        Mock::given(method("GET")).and(path(p)).respond_with(ResponseTemplate::new(200).set_body_bytes(body)).mount(server).await;
    }

    async fn mount_depot(server: &MockServer, product: &str, d: &testkit::BuiltDepot) {
        mount_bytes(server, &format!("/content-system/v2/meta/{}", manifest::galaxy_path(&d.hash)), d.manifest.clone()).await;
        for (cmd5, bytes) in &d.chunks {
            mount_bytes(server, &format!("{STORE_PATH}/{product}/{}", manifest::galaxy_path(cmd5)), bytes.clone()).await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/products/{product}/secure_link")))
            .and(query_param("generation", "2"))
            .and(query_param("_version", "2"))
            .and(query_param("path", "/"))
            .and(header("authorization", "Bearer gog-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"urls": [{
                "endpoint_name": "fastly",
                "url_format": "{base_url}/token=nva={expires_at}~token={token}{path}",
                "parameters": {
                    "base_url": server.uri(), "expires_at": 1700000000, "token": "tok",
                    "path": format!("/content-system/v2/store/{product}")
                }
            }]})))
            .mount(server)
            .await;
    }

    /// A content system for game 100 (build b-77) with an owned DLC 200, an unowned DLC 300,
    /// a German depot and a redistributable depot.
    async fn content_server() -> (MockServer, Vec<(&'static str, Vec<u8>)>) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        let base_files = vec![("Game.exe", (0..3000u32).map(|i| (i % 253) as u8).collect::<Vec<u8>>()), ("support/setup.ico", b"x".to_vec())];
        let dlc_files = vec![("DLC/dlc.pak", vec![5u8; 1200])];
        let base = testkit::depot(&base_files, &["support/setup.ico"]);
        let dlc = testkit::depot(&dlc_files, &[]);
        let manifest = testkit::build_manifest(
            "100",
            "b-77",
            vec![
                testkit::depot_ref("100", &["*"], &["64"], &base.hash, base.size),
                testkit::depot_ref("200", &["en-US"], &[], &dlc.hash, dlc.size),
                testkit::depot_ref("300", &["*"], &[], "aaaa0000unowned", 10),
                testkit::depot_ref("100", &["de-DE"], &[], "bbbb0000german", 10),
                serde_json::json!({"productId": "__redist", "redist": "MSVC2017_x64", "languages": ["*"], "manifest": "cccc0000redist", "size": 5}),
            ],
            &["DirectX"],
        );
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .and(query_param("generation", "2"))
            .and(query_param("_version", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [
                {"build_id": "b-beta", "branch": "beta", "generation": 2, "urls": test_urls(&format!("{}/manifests/beta", server.uri())), "version_name": "2.0"},
                {"build_id": "b-77", "branch": null, "generation": 2, "urls": test_urls(&format!("{}/manifests/b-77", server.uri())), "version_name": "1.0"}
            ]})))
            .mount(&server)
            .await;
        mount_bytes(&server, "/manifests/b-77", manifest).await;
        Mock::given(method("GET"))
            .and(path("/user/data/games"))
            .and(header("authorization", "Bearer gog-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"owned": [100, 200, 999]})))
            .mount(&server)
            .await;
        mount_depot(&server, "100", &base).await;
        mount_depot(&server, "200", &dlc).await;
        let mut expected = vec![base_files[0].clone()];
        expected.extend(dlc_files);
        (server, expected)
    }

    /// A build's `urls[]` as GOG sends it: a primary endpoint and a fallback-only one.
    fn test_urls(primary: &str) -> Value {
        serde_json::json!([
            {"endpoint_name": "fastly", "url": primary, "url_format": primary, "parameters": {}, "priority": 10, "max_fails": 100, "supports_generation": [1, 2], "fallback_only": false}
        ])
    }

    fn gog_db() -> Arc<std::sync::Mutex<Connection>> {
        let conn = Arc::new(std::sync::Mutex::new(crate::db::open_in_memory().unwrap()));
        crate::db::games::upsert_many(
            &conn.lock().unwrap(),
            &[crate::db::games::GameRow {
                store: "gog".into(),
                store_game_id: "100".into(),
                title: "Test Game".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn install_downloads_the_build_with_owned_dlc_then_verify_and_repair_work() {
        use crate::store::Progress;
        let (server, expected) = content_server().await;
        let conn = gog_db();
        let s = linked(&server).with_db(conn.clone());
        let game = GameKey { store: StoreId::Gog, id: "100".into() };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Test Game");

        let (tx, rx) = tokio::sync::watch::channel(Progress::default());
        let b = s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(b.build, "b-77");
        assert_eq!(b.size, 4200);
        assert_eq!(*rx.borrow(), Progress { bytes_done: 4200, bytes_total: 4200 });
        for (p, data) in &expected {
            assert_eq!(&std::fs::read(crate::install::paths::safe_join(&dir, p).unwrap()).unwrap(), data, "{p}");
        }
        assert!(!dir.join("support").exists());
        assert_eq!(s.latest_build(&game).await.unwrap(), "b-77");

        // Prerequisites and the build id reach the library cache.
        let extra = crate::db::games::list_by_store(&conn.lock().unwrap(), "gog").unwrap()[0].extra_json.clone().unwrap();
        let extra: Value = serde_json::from_str(&extra).unwrap();
        assert_eq!(extra["prerequisites"], serde_json::json!(["MSVC2017_x64", "DirectX"]));
        assert_eq!(extra["build_id"], "b-77");

        // Damage a file without changing its size; verify catches it and a re-install repairs it.
        std::fs::write(dir.join("DLC").join("dlc.pak"), vec![6u8; 1200]).unwrap();
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let report = s.verify(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(report.bad_files, vec!["DLC/dlc.pak"]);
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read(dir.join("DLC").join("dlc.pak")).unwrap(), vec![5u8; 1200]);
    }

    // --- Downloads (generation 1) ---

    /// Answers a `Range: bytes=a-b` request with those bytes (206), like GOG's CDN.
    struct RangeBody(Vec<u8>);

    impl wiremock::Respond for RangeBody {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            let range = req
                .headers
                .get("range")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.strip_prefix("bytes="))
                .and_then(|s| s.split_once('-'))
                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)));
            match range {
                Some((a, b)) if a <= b && b < self.0.len() => ResponseTemplate::new(206).set_body_bytes(self.0[a..=b].to_vec()),
                _ => ResponseTemplate::new(416),
            }
        }
    }

    const V1_TIMESTAMP: u64 = 40474204;
    const BASE_DEPOT: &str = "2186a8b1-3ac3-4223-af2e-e3b21dd8692b.json";
    const DLC_DEPOT: &str = "7c1e4f0a-5b2d-4e8f-9a61-0d3c2b1a4e5f.json";

    /// A content system where game 100 has only generation 1 builds (build 8001), in GOG's real
    /// shape: a base depot (with a support file and an empty file), an English depot of owned DLC
    /// 200 (one file of its own, one in the base game's main.bin), a depot of unowned DLC 300 and
    /// a DirectX redist. The build's first URL base serves the product manifest but fails for
    /// depot manifests; the second (fallback) base serves them.
    async fn v1_server() -> (MockServer, Vec<(&'static str, Vec<u8>)>) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        let base_files = vec![
            ("Game.exe", (0..3000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()),
            ("Logs/empty.log", vec![]),
            ("galaxy_setup.exe", b"x".to_vec()),
        ];
        let dlc_files = vec![("DLC/dlc.pak", vec![5u8; 1200])];
        let shared_files = vec![("DLC/shared.pak", vec![8u8; 300])];
        let mut b = testkit::V1Build::default();
        let base_size = b.depot("100", BASE_DEPOT, &base_files, &["galaxy_setup.exe"]);
        let dlc_size =
            b.depot("200", DLC_DEPOT, &dlc_files, &[]) + b.depot_in("200", "100", DLC_DEPOT, &shared_files, &[]);
        let repository = testkit::v1_product_manifest(
            "100",
            V1_TIMESTAMP,
            vec![
                testkit::v1_depot_ref(&["100"], &["Neutral"], BASE_DEPOT, base_size),
                testkit::v1_depot_ref(&["200"], &["English"], DLC_DEPOT, dlc_size),
                testkit::v1_depot_ref(&["300"], &["Neutral"], "unowned.json", 10),
                serde_json::json!({"redist": "DirectX", "executable": {"path": "__redist/DirectX/DXSETUP.exe"}}),
            ],
        );
        let build_urls = serde_json::json!([
            {"endpoint_name": "fastly", "url": format!("{}/a/repository.json", server.uri()), "priority": 10, "fallback_only": false},
            {"endpoint_name": "gcore", "url": format!("{}/b/repository.json", server.uri()), "priority": 1, "fallback_only": true}
        ]);
        // Asked for generation 2, GOG answers with the old builds; asked for generation 1, with
        // the real item shape.
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .and(query_param("generation", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [
                {"build_id": "8001", "generation": 1, "branch": null, "version_name": "", "urls": test_urls("https://x/unused")}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .and(query_param("generation", "1"))
            .and(query_param("_version", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [
                {"build_id": "8001", "legacy_build_id": V1_TIMESTAMP, "generation": 1, "branch": null, "version_name": "",
                 "urls": build_urls}
            ]})))
            .mount(&server)
            .await;
        mount_bytes(&server, "/a/repository.json", repository.clone()).await;
        mount_bytes(&server, "/b/repository.json", repository).await;
        for (name, bytes) in &b.depots {
            mount_status(&server, &format!("/a/{name}"), 503).await;
            mount_bytes(&server, &format!("/b/{name}"), bytes.clone()).await;
        }
        for (product, bin) in &b.bins {
            let depot_path = format!("/content-system/v1/depots/{product}/windows/{V1_TIMESTAMP}/");
            Mock::given(method("GET"))
                .and(path(format!("/products/{product}/secure_link")))
                .and(query_param("_version", "2"))
                .and(query_param("type", "depot"))
                .and(query_param("path", format!("/windows/{V1_TIMESTAMP}/")))
                .and(header("authorization", "Bearer gog-access"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"urls": [{
                    "endpoint_name": "fastly",
                    "url_format": "{base_url}/token=nva={expires_at}~token={token}{path}",
                    "parameters": {"base_url": server.uri(), "expires_at": 1700000000, "token": "tok", "path": depot_path}
                }]})))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/token=nva=1700000000~token=tok{depot_path}main.bin")))
                .respond_with(RangeBody(bin.clone()))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/user/data/games"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"owned": [100, 200]})))
            .mount(&server)
            .await;
        let mut expected = vec![base_files[0].clone(), base_files[1].clone()];
        expected.extend(dlc_files);
        expected.extend(shared_files);
        (server, expected)
    }

    #[tokio::test]
    async fn a_game_with_only_generation_1_builds_installs_from_main_bin_ranges() {
        use crate::store::Progress;
        let (server, expected) = v1_server().await;
        let conn = gog_db();
        let s = linked(&server).with_db(conn.clone());
        let game = GameKey { store: StoreId::Gog, id: "100".into() };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Test Game");

        let (tx, rx) = tokio::sync::watch::channel(Progress::default());
        let b = s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(b.build, "8001");
        assert_eq!(b.size, 4500);
        assert_eq!(*rx.borrow(), Progress { bytes_done: 4500, bytes_total: 4500 });
        // Files land at the install root (the empty one too, and the DLC file kept in the base
        // game's main.bin); the support file and its id folder don't.
        for (p, data) in &expected {
            assert_eq!(&std::fs::read(crate::install::paths::safe_join(&dir, p).unwrap()).unwrap(), data, "{p}");
        }
        assert!(!dir.join("100").exists() && !dir.join("galaxy_setup.exe").exists());
        assert_eq!(s.latest_build(&game).await.unwrap(), "8001");

        let extra = crate::db::games::list_by_store(&conn.lock().unwrap(), "gog").unwrap()[0].extra_json.clone().unwrap();
        let extra: Value = serde_json::from_str(&extra).unwrap();
        assert_eq!(extra["prerequisites"], serde_json::json!(["DirectX"]));
        assert_eq!(extra["build_id"], "8001");

        // Verify finds a damaged file and a re-install repairs it.
        std::fs::write(dir.join("Game.exe"), vec![0u8; 3000]).unwrap();
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let report = s.verify(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(report.bad_files, vec!["Game.exe"]);
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read(dir.join("Game.exe")).unwrap(), expected[0].1);
    }

    #[tokio::test]
    async fn a_game_with_a_generation_2_build_never_asks_for_generation_1() {
        let (server, _) = content_server().await;
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .and(query_param("generation", "1"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let game = GameKey { store: StoreId::Gog, id: "100".into() };
        assert_eq!(linked(&server).latest_build(&game).await.unwrap(), "b-77");
    }

    #[tokio::test]
    async fn a_game_with_no_build_of_either_generation_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})))
            .expect(2)
            .mount(&server)
            .await;
        let game = GameKey { store: StoreId::Gog, id: "100".into() };
        assert!(matches!(linked(&server).latest_build(&game).await.unwrap_err(), StoreError::Other(_)));
    }

    #[tokio::test]
    async fn a_rejected_manifest_download_is_auth_expired_and_hides_the_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/products/100/os/windows/builds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [
                {"build_id": "b", "generation": 2, "urls": test_urls(&format!("{}/manifests/b?sig=secret-sig", server.uri()))}
            ]})))
            .mount(&server)
            .await;
        let game = GameKey { store: StoreId::Gog, id: "100".into() };
        let tmp = tempfile::tempdir().unwrap();
        for (status, want_auth) in [(403u16, true), (503, false)] {
            let m = Mock::given(method("GET"))
                .and(path("/manifests/b"))
                .respond_with(ResponseTemplate::new(status))
                .mount_as_scoped(&server)
                .await;
            let (tx, _rx) = tokio::sync::watch::channel(crate::store::Progress::default());
            let err = linked(&server).install(&game, tmp.path(), tx, CancellationToken::new()).await.unwrap_err();
            if want_auth {
                assert_eq!(err, StoreError::AuthExpired);
            } else {
                assert!(matches!(err, StoreError::Network(_)), "{err:?}");
            }
            assert!(!err.to_string().contains("secret-sig"), "{err}");
            drop(m);
        }
    }

    #[tokio::test]
    async fn manifest_fetch_falls_back_to_the_next_url_on_5xx_but_not_on_auth_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json("refresh-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/m/primary")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
        Mock::given(method("GET")).and(path("/m/fallback")).respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec())).mount(&server).await;
        Mock::given(method("GET")).and(path("/m/denied")).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        let s = linked(&server);
        let u = |p: &str| format!("{}/m/{p}", server.uri());
        assert_eq!(s.fetch_first(&[u("primary"), u("fallback")]).await.unwrap(), b"ok");
        assert_eq!(s.fetch_first(&[u("denied"), u("fallback")]).await.unwrap_err(), StoreError::AuthExpired);
        assert!(matches!(s.fetch_first(&[u("primary")]).await.unwrap_err(), StoreError::Network(_)));
    }
}