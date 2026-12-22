pub mod auth;
pub mod engine;
pub mod launch;
pub mod library;
pub mod manifest;
#[cfg(test)]
pub mod testkit;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use sha1::Digest;
use tokio_util::sync::CancellationToken;

use crate::db::Connection;
use crate::downloads::RateLimiter;
use crate::secrets::SecretStore;
use manifest::Manifest;
use crate::store::{
    AccountStatus, GameKey, InstalledBuild, OwnedGame, ProgressSink, Store, StoreError, StoreId, VerifyReport,
};
use library::Asset;

/// `epic/<account_id>/refresh_token`: where an account's refresh token lives.
pub fn refresh_key(account_id: &str) -> String {
    format!("epic/{account_id}/refresh_token")
}

/// Called with `(old_id, new_id)` when Epic reports a different account id than the store was
/// created with (the placeholder `migrated` id). Must rename the account everywhere it is stored;
/// on `Err` the store keeps its old id.
pub type AccountIdChanged = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// Refresh the access token when less than this is left.
const EXPIRY_MARGIN: Duration = Duration::from_secs(600);

#[derive(Clone, Debug)]
pub struct EpicEndpoints {
    pub oauth: String,
    pub launcher: String,
    pub catalog: String,
}

impl Default for EpicEndpoints {
    fn default() -> Self {
        EpicEndpoints {
            oauth: "https://account-public-service-prod03.ol.epicgames.com".into(),
            launcher: "https://launcher-public-service-prod06.ol.epicgames.com".into(),
            catalog: "https://catalog-public-service-prod06.ol.epicgames.com".into(),
        }
    }
}

impl EpicEndpoints {
    /// Every service at one base URL (tests).
    pub fn all(base: &str) -> Self {
        EpicEndpoints { oauth: base.into(), launcher: base.into(), catalog: base.into() }
    }
}

struct Session {
    access_token: String,
    expires: Instant,
}

pub struct EpicStore {
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    ep: EpicEndpoints,
    session: tokio::sync::Mutex<Option<Session>>,
    assets: tokio::sync::Mutex<HashMap<String, Asset>>,
    limiter: Arc<RateLimiter>,
    db: Option<Arc<std::sync::Mutex<Connection>>>,
    /// Empty for a store that only signs in (it takes the id Epic reports).
    account_id: std::sync::Mutex<String>,
    /// The name from the last token response, used when there is no `accounts` row to read.
    token_name: std::sync::Mutex<Option<String>>,
    signed_out: std::sync::atomic::AtomicBool,
    on_account_id: Option<AccountIdChanged>,
}

fn secret_err(e: crate::secrets::SecretError) -> StoreError {
    StoreError::Other(e.to_string())
}

impl EpicStore {
    /// The store for one linked account. Pass an empty `account_id` for a sign-in-only store.
    pub fn new(secrets: Arc<dyn SecretStore>, http: reqwest::Client, account_id: String) -> Self {
        Self::with_endpoints(secrets, http, account_id, EpicEndpoints::default())
    }

    pub fn with_endpoints(
        secrets: Arc<dyn SecretStore>,
        http: reqwest::Client,
        account_id: String,
        ep: EpicEndpoints,
    ) -> Self {
        EpicStore {
            secrets,
            http,
            ep,
            session: tokio::sync::Mutex::new(None),
            assets: tokio::sync::Mutex::new(HashMap::new()),
            limiter: Arc::new(RateLimiter::new(None)),
            db: None,
            account_id: std::sync::Mutex::new(account_id),
            token_name: std::sync::Mutex::new(None),
            signed_out: std::sync::atomic::AtomicBool::new(false),
            on_account_id: None,
        }
    }

    /// Set by the account registry: renames the account when Epic reports its real id.
    pub fn with_on_account_id(mut self, f: AccountIdChanged) -> Self {
        self.on_account_id = Some(f);
        self
    }

    fn current_id(&self) -> String {
        self.account_id.lock().unwrap().clone()
    }

    /// A linked account (as opposed to a sign-in-only or signed-out store).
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
                .find(|a| a.store == "epic" && a.account_id == id)
                .map(|a| a.display_name)
        });
        from_db
            .or_else(|| self.token_name.lock().unwrap().clone())
            .unwrap_or_else(|| "Epic account".into())
    }

    /// Shares the app-wide download speed limit.
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// Lets the store record manifest details (prerequisites) in the library cache.
    pub fn with_db(mut self, db: Arc<std::sync::Mutex<Connection>>) -> Self {
        self.db = Some(db);
        self
    }

    /// A one-time code a game uses to sign in as the user (valid ~5 minutes). Never log it.
    pub async fn exchange_code(&self) -> Result<String, StoreError> {
        let v = self.get_json(&format!("{}/account/api/oauth/exchange", self.ep.oauth)).await?;
        v.get("code")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| StoreError::Other("Epic didn't return a launch code".into()))
    }

    /// Fetches and checks the current manifest for a game. Returns it with the CDN base URLs.
    async fn manifest(&self, game: &GameKey) -> Result<(Manifest, Vec<String>), StoreError> {
        let asset = self.asset(&game.id).await?;
        let url = format!(
            "{}/launcher/api/public/assets/v2/platform/Windows/namespace/{}/catalogItem/{}/app/{}/label/Live",
            self.ep.launcher,
            urlencoding::encode(&asset.namespace),
            urlencoding::encode(&asset.catalog_item_id),
            urlencoding::encode(&asset.app_name)
        );
        let v = self.get_json(&url).await?;
        let element = v
            .get("elements")
            .and_then(|e| e.get(0))
            .ok_or_else(|| StoreError::Other("Epic returned no manifest for this game".into()))?;
        let expected_hash = element.get("hash").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let mut manifest_urls = Vec::new();
        let mut base_urls = Vec::new();
        for m in element.get("manifests").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Some(uri) = m.get("uri").and_then(Value::as_str) else { continue };
            let base = uri.rsplit_once('/').map(|(b, _)| b.to_string()).unwrap_or_default();
            if !base_urls.contains(&base) {
                base_urls.push(base);
            }
            let params: Vec<String> = m
                .get("queryParams")
                .and_then(Value::as_array)
                .map(|ps| {
                    ps.iter()
                        .filter_map(|p| Some(format!("{}={}", p.get("name")?.as_str()?, p.get("value")?.as_str()?)))
                        .collect()
                })
                .unwrap_or_default();
            manifest_urls.push(if params.is_empty() { uri.to_string() } else { format!("{uri}?{}", params.join("&")) });
        }
        let mut last = StoreError::Network("no manifest URL worked".into());
        for url in manifest_urls {
            let bytes = match self.http.get(&url).timeout(Duration::from_secs(30)).send().await {
                Ok(r) if r.status().is_success() => match r.bytes().await {
                    Ok(b) => b,
                    Err(e) => {
                        last = StoreError::Network(e.without_url().to_string());
                        continue;
                    }
                },
                Ok(r) => {
                    last = StoreError::Network(format!("manifest download returned {}", r.status()));
                    continue;
                }
                Err(e) => {
                    last = StoreError::Network(e.without_url().to_string());
                    continue;
                }
            };
            if hex::encode(sha1::Sha1::digest(&bytes)) != expected_hash {
                return Err(StoreError::Corrupt("the manifest Epic sent doesn't match its hash".into()));
            }
            let parsed = manifest::parse(&bytes)?;
            self.record_manifest_info(game, &parsed);
            return Ok((parsed, base_urls));
        }
        Err(last)
    }

    /// Saves what the library and launcher need from a manifest (prerequisites, launch exe/command).
    fn record_manifest_info(&self, game: &GameKey, m: &Manifest) {
        let Some(db) = &self.db else { return };
        let json = serde_json::json!({
            "prerequisites": m.prereq_name.iter().collect::<Vec<_>>(),
            "launch_exe": m.launch_exe,
            "launch_command": m.launch_command,
        })
        .to_string();
        let _ = crate::db::games::set_extra_json(&db.lock().unwrap(), "epic", &game.id, &json);
    }

    /// Saves the refresh token (under the account's id, adopting the id Epic reports if it differs);
    /// returns the display name and the in-memory session to keep.
    fn persist_token(&self, t: auth::TokenResponse) -> Result<(String, Session), StoreError> {
        let current = self.current_id();
        let reported = t.account_id.clone().filter(|id| !id.is_empty() && *id != current);
        match reported {
            Some(new_id) => {
                self.secrets.set(&refresh_key(&new_id), &t.refresh_token).map_err(secret_err)?;
                let renamed = match (&self.on_account_id, current.is_empty()) {
                    (Some(rename), false) => rename(&current, &new_id),
                    _ => Ok(()),
                };
                match renamed {
                    Ok(()) => {
                        *self.account_id.lock().unwrap() = new_id;
                        if !current.is_empty() {
                            let _ = self.secrets.delete(&refresh_key(&current));
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "couldn't rename the Epic account to its real id");
                        let _ = self.secrets.delete(&refresh_key(&new_id));
                        self.secrets.set(&refresh_key(&current), &t.refresh_token).map_err(secret_err)?;
                    }
                }
            }
            None => self.secrets.set(&refresh_key(&current), &t.refresh_token).map_err(secret_err)?,
        }
        if let Some(n) = t.display_name.clone().filter(|n| !n.is_empty()) {
            *self.token_name.lock().unwrap() = Some(n);
        }
        self.signed_out.store(false, std::sync::atomic::Ordering::SeqCst);
        let name = t.display_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| self.display_name());
        let session = Session {
            access_token: t.access_token,
            expires: Instant::now() + Duration::from_secs(t.expires_in.unwrap_or(7200)),
        };
        Ok((name, session))
    }

    async fn save_token(&self, t: auth::TokenResponse) -> Result<String, StoreError> {
        let (name, session) = self.persist_token(t)?;
        *self.session.lock().await = Some(session);
        Ok(name)
    }

    /// Exchanges the code from Epic's redirect page for tokens. Returns the display name.
    pub async fn login_with_code(&self, code: &str) -> Result<String, StoreError> {
        let t = auth::request_token(
            &self.http,
            &self.ep.oauth,
            &[("grant_type", "authorization_code"), ("code", code), ("token_type", "eg1")],
        )
        .await?;
        self.save_token(t).await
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
            // A linked account without a token means the sign-in expired, not that it was never linked.
            return Err(if self.is_account() { StoreError::AuthExpired } else { StoreError::NotLinked });
        };
        match auth::request_token(
            &self.http,
            &self.ep.oauth,
            &[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("token_type", "eg1")],
        )
        .await
        {
            Ok(t) => {
                let (_, s) = self.persist_token(t)?;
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

    /// GET with the bearer token. On 401 the session is dropped and the call retried once.
    async fn get_json(&self, url: &str) -> Result<Value, StoreError> {
        for attempt in 0..2 {
            let token = self.access_token().await?;
            let resp = self
                .http
                .get(url)
                .bearer_auth(&token)
                .header(reqwest::header::USER_AGENT, auth::USER_AGENT)
                .send()
                .await
                .map_err(|e| StoreError::Network(e.without_url().to_string()))?;
            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                *self.session.lock().await = None;
                continue;
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(StoreError::AuthExpired);
            }
            if !status.is_success() {
                return Err(StoreError::Network(format!("Epic returned {status} for {}", strip_query(url))));
            }
            return resp.json().await.map_err(|e| StoreError::Other(format!("Epic response: {e}")));
        }
        Err(StoreError::AuthExpired)
    }

    async fn fetch_assets(&self) -> Result<Vec<Asset>, StoreError> {
        let v = self.get_json(&format!("{}/launcher/api/public/assets/Windows?label=Live", self.ep.launcher)).await?;
        let assets: Vec<Asset> =
            serde_json::from_value(v).map_err(|e| StoreError::Other(format!("Epic assets: {e}")))?;
        let assets = library::game_assets(assets);
        *self.assets.lock().await = assets.iter().map(|a| (a.app_name.clone(), a.clone())).collect();
        Ok(assets)
    }

    async fn catalog_item(&self, asset: &Asset) -> Result<Value, StoreError> {
        let url = format!(
            "{}/catalog/api/shared/namespace/{}/bulk/items?id={}&includeDLCDetails=true&includeMainGameDetails=true&country=US&locale=en",
            self.ep.catalog,
            urlencoding::encode(&asset.namespace),
            urlencoding::encode(&asset.catalog_item_id)
        );
        let v = self.get_json(&url).await?;
        Ok(v.get(&asset.catalog_item_id).cloned().unwrap_or(Value::Null))
    }

    /// The launcher asset for a game, fetching the asset list if it isn't cached yet.
    pub async fn asset(&self, app_name: &str) -> Result<Asset, StoreError> {
        if let Some(a) = self.assets.lock().await.get(app_name) {
            return Ok(a.clone());
        }
        self.fetch_assets()
            .await?
            .into_iter()
            .find(|a| a.app_name == app_name)
            .ok_or_else(|| StoreError::Other(format!("{app_name} is not in your Epic library")))
    }

    /// An installed game's program and the arguments its files give it.
    async fn launch_files(&self, game: &GameKey, dir: &Path) -> Result<(std::path::PathBuf, String), StoreError> {
        let saved = self.db.as_ref().and_then(|db| {
            crate::db::games::list_by_store(&db.lock().unwrap(), "epic")
                .ok()?
                .into_iter()
                .find(|g| g.store_game_id == game.id)
                .and_then(|g| launch_info(g.extra_json.as_deref()))
        });
        let (launch_exe, launch_command) = match saved {
            Some(info) => info,
            None => {
                // Installed before launch info was saved: read it from the manifest once.
                let (m, _) = self.manifest(game).await?;
                (m.launch_exe, m.launch_command)
            }
        };
        let exe = crate::install::paths::safe_join(dir, &launch_exe)?;
        if !exe.is_file() {
            return Err(StoreError::Other("Game files are missing. Try Verify.".into()));
        }
        Ok((exe, launch_command))
    }
}

/// `(launch_exe, launch_command)` saved from a game's manifest, if any.
pub fn launch_info(extra_json: Option<&str>) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(extra_json?).ok()?;
    let exe = v.get("launch_exe")?.as_str().filter(|s| !s.is_empty())?.to_string();
    let cmd = v.get("launch_command").and_then(Value::as_str).unwrap_or("").to_string();
    Some((exe, cmd))
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

#[async_trait::async_trait]
impl Store for EpicStore {
    fn id(&self) -> StoreId {
        StoreId::Epic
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
            // Offline still counts as linked. (The name is read after the refresh, which may rename.)
            _ => AccountStatus::Linked { display_name: self.display_name() },
        }
    }

    async fn logout(&self) -> Result<(), StoreError> {
        if let Some(s) = self.session.lock().await.take() {
            let _ = self
                .http
                .delete(format!("{}/account/api/oauth/sessions/kill/{}", self.ep.oauth, s.access_token))
                .bearer_auth(&s.access_token)
                .send()
                .await;
        }
        self.secrets.delete(&refresh_key(&self.current_id())).map_err(secret_err)?;
        self.signed_out.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn program(&self, game: &GameKey, dir: &Path) -> Result<std::path::PathBuf, StoreError> {
        // Without the sign-in code a start uses up.
        Ok(self.launch_files(game, dir).await?.0)
    }

    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<crate::store::LaunchSpec, StoreError> {
        let (exe, launch_command) = self.launch_files(game, dir).await?;
        let cwd = exe.parent().map(Path::to_path_buf).unwrap_or_else(|| dir.to_path_buf());
        let code = self.exchange_code().await?;
        let name = self.display_name();
        let account = self.current_id();
        let args = launch::epic_launch_args(&launch_command, &code, &game.id, &name, &account, &launch::user_locale());
        Ok(crate::store::LaunchSpec { exe, args, cwd })
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        let assets = self.fetch_assets().await?;
        let results: Vec<Result<Option<OwnedGame>, StoreError>> = futures::stream::iter(assets)
            .map(|a| async move { self.catalog_item(&a).await.map(|item| library::to_owned_game(&a, &item)) })
            .buffer_unordered(16)
            .collect()
            .await;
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
        let (m, base_urls) = self.manifest(game).await?;
        let source = engine::CdnChunkSource { http: self.http.clone(), base_urls };
        let env = crate::install::EngineEnv {
            limiter: &self.limiter,
            free_space: &crate::downloads::disk::RealFreeSpace,
            cache_cap: crate::install::DEFAULT_CACHE_CAP,
        };
        engine::install(&m, dir, &source, progress, cancel, &env).await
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
        let (m, _) = self.manifest(game).await?;
        let report = engine::verify(&m, dir, progress, cancel).await?;
        if !report.ok {
            crate::install::journal::forget(dir, &report.bad_files)?;
        }
        Ok(report)
    }

    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError> {
        Ok(self.asset(&game.id).await?.build_version)
    }

    async fn description(&self, game: &GameKey) -> Result<Option<String>, StoreError> {
        let item = self.catalog_item(&self.asset(&game.id).await?).await?;
        Ok(["longDescription", "description"]
            .iter()
            .filter_map(|k| item.get(*k).and_then(Value::as_str))
            .map(crate::store::text::html_to_text)
            .find(|t| !t.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LibraryService;
    use crate::secrets::{MemorySecrets, SecretStore};
    use crate::store::{AccountStatus, Store, StoreError, StoreId};
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{body_string_contains, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fixture(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/epic").join(name);
        std::fs::read_to_string(p).unwrap()
    }

    fn token_json() -> serde_json::Value {
        serde_json::json!({
            "access_token": "eg1~access", "expires_in": 7200, "expires_at": "2026-12-19T20:00:00.000Z",
            "refresh_token": "eg1~refresh-2", "account_id": "acc1", "displayName": "Ed"
        })
    }

    async fn store(server: &MockServer, secrets: Arc<MemorySecrets>) -> EpicStore {
        let ep = EpicEndpoints::all(&server.uri());
        EpicStore::with_endpoints(secrets, reqwest::Client::new(), "acc1".into(), ep)
    }

    #[tokio::test]
    async fn login_with_code_saves_refresh_token_and_returns_name() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        let s = store(&server, secrets.clone()).await;
        assert_eq!(s.login_with_code("abc").await.unwrap(), "Ed");
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("eg1~refresh-2"));
        assert_eq!(s.status().await, AccountStatus::Linked { display_name: "Ed".into() });
    }

    fn token_and_exchange_mocks(server: &MockServer) -> impl std::future::Future<Output = ()> + '_ {
        async move {
            Mock::given(method("POST"))
                .and(path("/account/api/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path("/account/api/oauth/exchange"))
                .and(wiremock::matchers::header("authorization", "Bearer eg1~access"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "expiresInSeconds": 300, "code": "xyz", "creatingClientId": "34a02cf8f4414e29b15921876da36f9a"
                })))
                .mount(server)
                .await;
        }
    }

    fn db_with_launch_info(exe: &str) -> Arc<Mutex<crate::db::Connection>> {
        let conn = Arc::new(Mutex::new(crate::db::open_in_memory().unwrap()));
        crate::db::games::upsert_many(
            &conn.lock().unwrap(),
            &[crate::db::games::GameRow {
                store: "epic".into(),
                store_game_id: "Fortnite".into(),
                title: "Fortnite".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: Some(serde_json::json!({"launch_exe": exe, "launch_command": "-fromtest"}).to_string()),
                owners: Vec::new(),
            }],
        )
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn exchange_code_uses_the_access_token() {
        let server = MockServer::start().await;
        token_and_exchange_mocks(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets).await;
        assert_eq!(s.exchange_code().await.unwrap(), "xyz");
    }

    #[tokio::test]
    async fn launch_spec_points_at_the_game_exe_with_sign_in_arguments() {
        let server = MockServer::start().await;
        token_and_exchange_mocks(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        let s = store(&server, secrets.clone()).await.with_db(db_with_launch_info("FortniteGame/Binaries/Win64/FortniteLauncher.exe"));
        s.login_with_code("abc").await.unwrap(); // saves name and account id
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("FortniteGame").join("Binaries").join("Win64");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::write(exe_dir.join("FortniteLauncher.exe"), b"MZ").unwrap();
        let game = crate::store::GameKey { store: StoreId::Epic, id: "Fortnite".into() };
        let spec = s.launch_spec(&game, tmp.path()).await.unwrap();
        assert_eq!(spec.exe, exe_dir.join("FortniteLauncher.exe"));
        assert_eq!(spec.cwd, exe_dir);
        assert_eq!(spec.args[0], "-fromtest");
        assert!(spec.args.contains(&"-AUTH_PASSWORD=xyz".to_string()));
        assert!(spec.args.contains(&"-epicuserid=acc1".to_string()));
        assert!(spec.args.contains(&"-epicusername=Ed".to_string()));
        assert!(spec.args.contains(&"-epicapp=Fortnite".to_string()));
    }

    #[tokio::test]
    async fn the_program_is_found_without_signing_in() {
        let server = MockServer::start().await; // answers nothing
        let s = store(&server, Arc::new(MemorySecrets::default())).await.with_db(db_with_launch_info("Game.exe"));
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Game.exe"), b"MZ").unwrap();
        let game = crate::store::GameKey { store: StoreId::Epic, id: "Fortnite".into() };
        assert_eq!(s.program(&game, tmp.path()).await.unwrap(), tmp.path().join("Game.exe"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn launch_spec_says_to_verify_when_the_exe_is_missing() {
        let server = MockServer::start().await;
        token_and_exchange_mocks(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets).await.with_db(db_with_launch_info("Game.exe"));
        let tmp = tempfile::tempdir().unwrap();
        let game = crate::store::GameKey { store: StoreId::Epic, id: "Fortnite".into() };
        match s.launch_spec(&game, tmp.path()).await.unwrap_err() {
            StoreError::Other(m) => assert!(m.contains("Try Verify"), "{m}"),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    fn launch_info_reads_exe_and_command() {
        assert_eq!(
            launch_info(Some(r#"{"prerequisites":[],"launch_exe":"A/b.exe","launch_command":"-x"}"#)),
            Some(("A/b.exe".to_string(), "-x".to_string()))
        );
        assert_eq!(launch_info(Some(r#"{"prerequisites":["x"]}"#)), None);
        assert_eq!(launch_info(None), None);
    }

    #[tokio::test]
    async fn eula_required_explains_what_to_do() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorCode": "errors.com.epicgames.oauth.corrective_action_required",
                "message": "Corrective action is required to continue.",
                "metadata": {"correctiveAction": "EULA_ACCEPTANCE", "continuation": "c640"}
            })))
            .mount(&server)
            .await;
        let s = store(&server, Arc::new(MemorySecrets::default())).await;
        match s.login_with_code("abc").await.unwrap_err() {
            StoreError::Other(msg) => {
                assert!(msg.contains("terms"), "{msg}");
                assert!(msg.contains("store.epicgames.com"), "{msg}");
            }
            e => panic!("expected an explanation, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn simultaneous_callers_share_one_token_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()).set_delay(std::time::Duration::from_millis(200)))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets).await;
        let (a, b) = tokio::join!(s.status(), s.status());
        assert_eq!(a, AccountStatus::Linked { display_name: "Ed".into() });
        assert_eq!(b, AccountStatus::Linked { display_name: "Ed".into() });
        let posts = server.received_requests().await.unwrap().into_iter().filter(|r| r.method == wiremock::http::Method::POST).count();
        assert_eq!(posts, 1);
    }

    #[tokio::test]
    async fn not_linked_without_a_refresh_token() {
        let server = MockServer::start().await;
        // A sign-in-only store (no account yet).
        let s = EpicStore::with_endpoints(
            Arc::new(MemorySecrets::default()),
            reqwest::Client::new(),
            String::new(),
            EpicEndpoints::all(&server.uri()),
        );
        assert_eq!(s.status().await, AccountStatus::NotLinked);
        assert_eq!(s.fetch_library().await.unwrap_err(), StoreError::NotLinked);
        // A linked account whose token is gone needs signing in again.
        let s = store(&server, Arc::new(MemorySecrets::default())).await;
        assert_eq!(s.status().await, AccountStatus::NeedsReauth);
        assert_eq!(s.fetch_library().await.unwrap_err(), StoreError::AuthExpired);
    }

    #[tokio::test]
    async fn login_on_a_sign_in_store_takes_the_reported_account_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        let s = EpicStore::with_endpoints(secrets.clone(), reqwest::Client::new(), String::new(), EpicEndpoints::all(&server.uri()));
        assert_eq!(s.login_with_code("abc").await.unwrap(), "Ed");
        assert_eq!(s.account_id(), "acc1");
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("eg1~refresh-2"));
    }

    #[tokio::test]
    async fn fetch_library_lists_downloadable_games() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/launcher/api/public/assets/Windows"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("assets.json")))
            .mount(&server)
            .await;
        let catalog: serde_json::Value = serde_json::from_str(&fixture("catalog.json")).unwrap();
        for (id, item) in catalog.as_object().unwrap() {
            let ns = item["namespace"].as_str().unwrap();
            Mock::given(method("GET"))
                .and(path(format!("/catalog/api/shared/namespace/{ns}/bulk/items")))
                .and(wiremock::matchers::query_param("id", id.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ id: item })))
                .mount(&server)
                .await;
        }
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~refresh-1").unwrap();
        let s = store(&server, secrets.clone()).await;
        let mut titles: Vec<_> = s.fetch_library().await.unwrap().into_iter().map(|g| g.title).collect();
        titles.sort();
        assert_eq!(titles, vec!["An EA Game", "Assassin's Creed Valhalla", "Hades"]);
        // The rotated refresh token is saved.
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("eg1~refresh-2"));
    }

    #[tokio::test]
    async fn description_comes_from_the_catalog_as_plain_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/launcher/api/public/assets/Windows"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("assets.json")))
            .mount(&server)
            .await;
        let catalog: serde_json::Value = serde_json::from_str(&fixture("catalog.json")).unwrap();
        let assets: Vec<serde_json::Value> = serde_json::from_str(&fixture("assets.json")).unwrap();
        let asset = assets
            .iter()
            .find(|a| catalog.get(a["catalogItemId"].as_str().unwrap()).is_some_and(|i| i["title"] == "Hades"))
            .unwrap();
        let (app, ns, id) = (asset["appName"].as_str().unwrap(), asset["namespace"].as_str().unwrap(), asset["catalogItemId"].as_str().unwrap());
        let mut item = catalog[id].clone();
        item["description"] = "Short.".into();
        item["longDescription"] = "<p>Defy the <b>god</b> of the dead.</p>".into();
        Mock::given(method("GET"))
            .and(path(format!("/catalog/api/shared/namespace/{ns}/bulk/items")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ id: item })))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~refresh-1").unwrap();
        let s = store(&server, secrets).await;
        let game = GameKey { store: StoreId::Epic, id: app.into() };
        assert_eq!(s.description(&game).await.unwrap().as_deref(), Some("Defy the god of the dead."));
    }

    #[tokio::test]
    async fn revoked_refresh_token_needs_reauth_and_keeps_cached_games() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorCode": "errors.com.epicgames.account.auth_token.invalid_refresh_token",
                "errorMessage": "Sorry the refresh token is invalid"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(".*"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~old").unwrap();
        let s = Arc::new(store(&server, secrets).await);

        let conn = Arc::new(Mutex::new(crate::db::open_in_memory().unwrap()));
        crate::db::games::upsert_many(
            &conn.lock().unwrap(),
            &[crate::db::games::GameRow {
                store: "epic".into(),
                store_game_id: "Fortnite_Hades".into(),
                title: "Hades".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        let lib = LibraryService::new(crate::accounts::AccountRegistry::with_stores(conn.clone(), vec![s.clone()]), conn);

        assert_eq!(s.fetch_library().await.unwrap_err(), StoreError::AuthExpired);
        assert_eq!(s.status().await, AccountStatus::NeedsReauth);
        let results = lib.refresh().await;
        assert_eq!(results[0].store, StoreId::Epic);
        assert_eq!(results[0].account_id, "acc1");
        assert_eq!(results[0].result, Err(StoreError::AuthExpired));
        assert_eq!(lib.cached().len(), 1);
    }

    #[tokio::test]
    async fn offline_refresh_is_a_network_error_and_keeps_the_account_linked() {
        // Nothing listens on this port.
        let ep = EpicEndpoints::all("http://127.0.0.1:9");
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        // The name comes from the accounts table.
        let conn = Arc::new(Mutex::new(crate::db::open_in_memory().unwrap()));
        crate::db::accounts::upsert(
            &conn.lock().unwrap(),
            &crate::db::accounts::AccountRow { store: "epic".into(), account_id: "acc1".into(), display_name: "Ed".into(), added_at: 1 },
        )
        .unwrap();
        let s = EpicStore::with_endpoints(secrets, reqwest::Client::new(), "acc1".into(), ep).with_db(conn);
        assert!(matches!(s.fetch_library().await.unwrap_err(), StoreError::Network(_)));
        assert_eq!(s.status().await, AccountStatus::Linked { display_name: "Ed".into() });
    }

    #[tokio::test]
    async fn install_downloads_from_the_cdn_then_verify_and_repair_work() {
        use crate::epic::testkit;
        use crate::store::{GameKey, Progress};
        use sha1::Digest;
        use tokio_util::sync::CancellationToken;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/launcher/api/public/assets/Windows"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("assets.json")))
            .mount(&server)
            .await;
        let files = vec![("Hades.exe", vec![5u8; 3000]), ("Content/Win/Main.pak", (0..4000u32).map(|i| i as u8).collect())];
        let built = testkit::build("1.38290.1", &files, "VC++ 2019 Redist");
        let manifest_hash = hex::encode(sha1::Sha1::digest(&built.manifest));
        Mock::given(method("GET"))
            .and(path(
                "/launcher/api/public/assets/v2/platform/Windows/namespace/ns-hades/catalogItem/cat-hades/app/Fortnite_Hades/label/Live",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "elements": [{
                    "appName": "Fortnite_Hades", "labelName": "Live", "buildVersion": "1.38290.1",
                    "hash": manifest_hash,
                    "manifests": [
                        {"uri": format!("{}/dead/Builds/x/Hades.manifest", "http://127.0.0.1:9")},
                        {"uri": format!("{}/cdn/Builds/x/Hades.manifest", server.uri()),
                         "queryParams": [{"name": "f_token", "value": "abc"}]}
                    ]
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cdn/Builds/x/Hades.manifest"))
            .and(wiremock::matchers::query_param("f_token", "abc"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(built.manifest.clone()))
            .mount(&server)
            .await;
        let parsed = crate::epic::manifest::parse(&built.manifest).unwrap();
        for c in parsed.chunks.values() {
            let rel = crate::epic::manifest::chunk_path(parsed.version, c);
            Mock::given(method("GET"))
                .and(path(format!("/cdn/Builds/x/{rel}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(built.chunks[&c.guid].clone()))
                .mount(&server)
                .await;
        }

        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let conn = Arc::new(Mutex::new(crate::db::open_in_memory().unwrap()));
        crate::db::games::upsert_many(
            &conn.lock().unwrap(),
            &[crate::db::games::GameRow {
                store: "epic".into(),
                store_game_id: "Fortnite_Hades".into(),
                title: "Hades".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        let s = store(&server, secrets).await.with_db(conn.clone());
        let game = GameKey { store: StoreId::Epic, id: "Fortnite_Hades".into() };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Hades");

        let (tx, rx) = tokio::sync::watch::channel(Progress::default());
        let b = s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(b.build, "1.38290.1");
        assert_eq!(b.size, 7000);
        assert_eq!(*rx.borrow(), Progress { bytes_done: 7000, bytes_total: 7000 });
        assert_eq!(std::fs::read(dir.join("Content").join("Win").join("Main.pak")).unwrap(), files[1].1);
        assert_eq!(s.latest_build(&game).await.unwrap(), "1.38290.1");

        // Prerequisites and launch info from the manifest reach the library cache.
        let lib = LibraryService::new(crate::accounts::AccountRegistry::with_stores(conn.clone(), vec![]), conn.clone());
        assert_eq!(lib.cached()[0].game.prerequisites, vec!["VC++ 2019 Redist"]);
        let extra = crate::db::games::list_by_store(&conn.lock().unwrap(), "epic").unwrap()[0].extra_json.clone();
        assert_eq!(launch_info(extra.as_deref()), Some(("Game.exe".to_string(), "-fromtest".to_string())));

        // Damage a file without changing its size; verify catches it and a re-install repairs it.
        std::fs::write(dir.join("Hades.exe"), vec![6u8; 3000]).unwrap();
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let report = s.verify(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(report.bad_files, vec!["Hades.exe"]);
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        s.install(&game, &dir, tx, CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read(dir.join("Hades.exe")).unwrap(), vec![5u8; 3000]);
    }

    #[tokio::test]
    async fn a_failed_manifest_download_does_not_leak_its_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/launcher/api/public/assets/Windows"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("assets.json")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("/launcher/api/public/assets/v2/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "elements": [{"hash": "00", "manifests": [
                    {"uri": "http://127.0.0.1:9/Builds/x/m.manifest", "queryParams": [{"name": "f_token", "value": "SECRET-TOKEN"}]}
                ]}]
            })))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets).await;
        let game = crate::store::GameKey { store: StoreId::Epic, id: "Fortnite_Hades".into() };
        let (tx, _rx) = tokio::sync::watch::channel(crate::store::Progress::default());
        let tmp = tempfile::tempdir().unwrap();
        let err = s.install(&game, tmp.path(), tx, tokio_util::sync::CancellationToken::new()).await.unwrap_err();
        assert!(matches!(err, StoreError::Network(_)));
        assert!(!err.to_string().contains("SECRET-TOKEN"), "{err}");
    }

    #[tokio::test]
    async fn a_manifest_with_the_wrong_hash_is_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/launcher/api/public/assets/Windows"))
            .respond_with(ResponseTemplate::new(200).set_body_string(fixture("assets.json")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("/launcher/api/public/assets/v2/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "elements": [{"hash": "00", "manifests": [{"uri": format!("{}/cdn/m.manifest", server.uri())}]}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cdn/m.manifest"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"whatever".to_vec()))
            .mount(&server)
            .await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets).await;
        let game = crate::store::GameKey { store: StoreId::Epic, id: "Fortnite_Hades".into() };
        let (tx, _rx) = tokio::sync::watch::channel(crate::store::Progress::default());
        let tmp = tempfile::tempdir().unwrap();
        let r = s.install(&game, tmp.path(), tx, tokio_util::sync::CancellationToken::new()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))));
    }

    #[tokio::test]
    async fn logout_forgets_the_account() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE")).respond_with(ResponseTemplate::new(204)).mount(&server).await;
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set("epic/acc1/refresh_token", "eg1~r").unwrap();
        let s = store(&server, secrets.clone()).await;
        s.logout().await.unwrap();
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap(), None);
        assert_eq!(s.status().await, AccountStatus::NotLinked);
    }
}
