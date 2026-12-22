//! Amazon Games. Amazon has no public API for this; the requests follow nile (GPL-3.0), the client
//! Heroic uses.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use prost::Message;
use serde_json::{json, Value};
use sha2::Digest;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::db::{games, Connection};
use crate::downloads::RateLimiter;
use crate::install::engine::{self, FileCheck, HashAlgo};
use crate::install::{archive, paths::safe_join, EngineEnv};
use crate::secrets::SecretStore;
use crate::store::{AccountStatus, GameKey, InstalledBuild, LaunchSpec, OwnedGame, ProgressSink, Store, StoreError, StoreId, VerifyReport};

const DEVICE_TYPE: &str = "A2UMVHOX7UP4V7";
const APP: &str = "AGSLauncher for Windows";
const APP_VERSION: &str = "1.0.0";
const KEY_ID: &str = "d5dc8b8b-86c8-4fc4-ae93-18c0def5314d";
const ENTITLEMENTS: &str = "com.amazon.animusdistributionservice.entitlement.AnimusEntitlementsService.GetEntitlements";
const DOWNLOAD: &str = "com.amazon.animusdistributionservice.external.AnimusDistributionService.GetGameDownload";

pub fn refresh_key(account_id: &str) -> String {
    format!("amazon/{account_id}/refresh_token")
}

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub auth: String,
    pub games: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints { auth: "https://api.amazon.com".into(), games: "https://gaming.amazon.com".into() }
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    rustls::crypto::aws_lc_rs::default_provider().secure_random.fill(&mut b).expect("Windows has random numbers");
    b
}

/// One try at signing in: the made-up device it is for, and the secret that proves the reply is ours.
#[derive(Clone)]
pub struct Attempt {
    serial: String,
    verifier: String,
}

impl Attempt {
    pub fn new() -> Attempt {
        Attempt { serial: hex::encode_upper(random::<16>()), verifier: URL_SAFE_NO_PAD.encode(random::<32>()) }
    }

    fn client_id(&self) -> String {
        hex::encode(format!("{}#{DEVICE_TYPE}", self.serial))
    }

    /// Amazon's sign-in page.
    pub fn url(&self) -> Url {
        let any = "http://specs.openid.net/auth/2.0/identifier_select";
        let device = format!("device:{}", self.client_id());
        let challenge = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&self.verifier));
        let query = [
            ("openid.ns", "http://specs.openid.net/auth/2.0"),
            ("openid.claimed_id", any),
            ("openid.identity", any),
            ("openid.mode", "checkid_setup"),
            ("openid.oa2.scope", "device_auth_access"),
            ("openid.ns.oa2", "http://www.amazon.com/ap/ext/oauth/2"),
            ("openid.oa2.response_type", "code"),
            ("openid.oa2.code_challenge_method", "S256"),
            ("openid.oa2.client_id", &device),
            ("language", "en_US"),
            ("marketPlaceId", "ATVPDKIKX0DER"),
            ("openid.return_to", "https://www.amazon.com"),
            ("openid.pape.max_auth_age", "0"),
            ("openid.assoc_handle", "amzn_sonic_games_launcher"),
            ("pageId", "amzn_sonic_games_launcher"),
            ("openid.oa2.code_challenge", &challenge),
        ];
        Url::parse_with_params("https://www.amazon.com/ap/signin", query).expect("a fixed address")
    }
}

impl Default for Attempt {
    fn default() -> Self {
        Self::new()
    }
}

/// The code Amazon sends back with when signed in, and nothing from any other address.
pub fn code_from_redirect(url: &Url) -> Option<String> {
    let amazons = url.scheme() == "https" && url.host_str().is_some_and(|h| h == "amazon.com" || h.ends_with(".amazon.com"));
    url.query_pairs().find(|(k, v)| amazons && k == "openid.oa2.authorization_code" && !v.is_empty()).map(|(_, v)| v.into_owned())
}

/// What is kept of a sign-in: the device it belongs to and Amazon's refresh token.
fn to_secret(serial: &str, refresh: &str) -> String {
    format!("{serial}\n{refresh}")
}

pub struct SignedIn {
    pub account_id: String,
    pub name: String,
    pub secret: String,
}

fn net(e: reqwest::Error) -> StoreError {
    StoreError::Network(e.without_url().to_string())
}

/// Trades the code for a sign-in.
pub async fn sign_in(http: &reqwest::Client, ep: &Endpoints, attempt: &Attempt, code: &str) -> Result<SignedIn, StoreError> {
    let body = json!({
        "auth_data": { "authorization_code": code, "client_domain": "DeviceLegacy", "client_id": attempt.client_id(), "code_algorithm": "SHA-256", "code_verifier": attempt.verifier, "use_global_authentication": false },
        "registration_data": { "app_name": APP, "app_version": APP_VERSION, "device_model": "Windows", "device_name": null, "device_serial": attempt.serial, "device_type": DEVICE_TYPE, "domain": "Device", "os_version": "10.0.19044.0" },
        "requested_extensions": ["customer_info", "device_info"],
        "requested_token_type": ["bearer", "mac_dms"],
        "user_context_map": {},
    });
    let r = http.post(format!("{}/auth/register", ep.auth)).json(&body).send().await.map_err(net)?;
    let status = r.status();
    let v: Value = r.json().await.map_err(net)?;
    let ok = &v["response"]["success"];
    let who = &ok["extensions"]["customer_info"];
    match (who["user_id"].as_str(), ok["tokens"]["bearer"]["refresh_token"].as_str()) {
        (Some(id), Some(refresh)) if !id.is_empty() && !refresh.is_empty() => Ok(SignedIn {
            account_id: id.into(),
            name: ["given_name", "name"].iter().filter_map(|k| who[k].as_str()).find(|n| !n.is_empty()).unwrap_or("Amazon account").into(),
            secret: to_secret(&attempt.serial, refresh),
        }),
        _ => Err(StoreError::Other(format!("Amazon didn't accept the sign-in ({status})"))),
    }
}

/// Amazon's file list, as protobuf messages.
mod list {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Header {
        #[prost(message, optional, tag = "1")]
        pub compression: Option<Compression>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Compression {
        #[prost(int32, tag = "1")]
        pub algorithm: i32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Manifest {
        #[prost(message, repeated, tag = "1")]
        pub packages: Vec<Package>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Package {
        #[prost(message, repeated, tag = "2")]
        pub files: Vec<File>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct File {
        #[prost(string, tag = "1")]
        pub path: String,
        #[prost(int64, tag = "3")]
        pub size: i64,
        #[prost(message, optional, tag = "5")]
        pub hash: Option<Hash>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Hash {
        #[prost(int32, tag = "1")]
        pub algorithm: i32,
        #[prost(bytes = "vec", tag = "2")]
        pub value: Vec<u8>,
    }
}

/// Reads the file list: a length, a header saying how the rest is packed, and the list itself.
fn read_list(data: &[u8]) -> Result<Vec<list::File>, StoreError> {
    let bad = |e: &dyn std::fmt::Display| StoreError::Corrupt(format!("Amazon's file list: {e}"));
    let len = data.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize).ok_or_else(|| bad(&"too short"))?;
    let (head, body) = data[4..].split_at_checked(len).ok_or_else(|| bad(&"too short"))?;
    let packed = list::Header::decode(head).map_err(|e| bad(&e))?.compression.is_some_and(|c| c.algorithm == 1);
    let mut plain = Vec::new();
    let body = if !packed {
        body
    } else {
        let mut from = std::io::Cursor::new(body);
        let done = if body.starts_with(b"\xFD7zXZ\0") { lzma_rs::xz_decompress(&mut from, &mut plain) } else { lzma_rs::lzma_decompress(&mut from, &mut plain) };
        done.map_err(|e| bad(&format!("{e:?}")))?;
        &plain
    };
    let files: Vec<_> = list::Manifest::decode(body).map_err(|e| bad(&e))?.packages.into_iter().flat_map(|p| p.files).collect();
    if files.is_empty() { Err(bad(&"it's empty")) } else { Ok(files) }
}

/// Adds to the path of an address, keeping what follows the `?`.
fn under(base: &str, more: &str) -> Result<String, StoreError> {
    let mut u = Url::parse(base).map_err(|_| StoreError::Network("Amazon gave no usable download address".into()))?;
    u.set_path(&format!("{}/{more}", u.path().trim_end_matches('/')));
    Ok(u.into())
}

struct Offer {
    version: String,
    url: String,
}

pub struct AmazonStore {
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    account_id: String,
    db: Arc<Mutex<Connection>>,
    limiter: Arc<RateLimiter>,
    ep: Endpoints,
    token: tokio::sync::Mutex<Option<(Instant, String)>>,
    /// Which entitlement each game's files are asked for with.
    entitlements: Mutex<HashMap<String, String>>,
}

impl AmazonStore {
    pub fn new(secrets: Arc<dyn SecretStore>, http: reqwest::Client, account_id: String, db: Arc<Mutex<Connection>>, limiter: Arc<RateLimiter>, ep: Endpoints) -> AmazonStore {
        AmazonStore { secrets, http, account_id, db, limiter, ep, token: Default::default(), entitlements: Default::default() }
    }

    fn saved(&self) -> Result<(String, String), StoreError> {
        let s = self.secrets.get(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))?;
        s.as_deref().and_then(|s| s.split_once('\n')).map(|(a, b)| (a.into(), b.into())).ok_or(StoreError::AuthExpired)
    }

    async fn access(&self) -> Result<String, StoreError> {
        let mut held = self.token.lock().await;
        if let Some((_, t)) = held.as_ref().filter(|(until, _)| *until > Instant::now()) {
            return Ok(t.clone());
        }
        let (_, refresh) = self.saved()?;
        let body = json!({ "source_token": refresh, "source_token_type": "refresh_token", "requested_token_type": "access_token", "app_name": APP, "app_version": APP_VERSION });
        let r = self.http.post(format!("{}/auth/token", self.ep.auth)).json(&body).send().await.map_err(net)?;
        let status = r.status();
        if status == 400 || status == 401 || status == 403 {
            let _ = self.secrets.delete(&refresh_key(&self.account_id));
            return Err(StoreError::AuthExpired);
        }
        let v: Value = r.error_for_status().map_err(net)?.json().await.map_err(net)?;
        let token = v["access_token"].as_str().ok_or_else(|| StoreError::Network("Amazon gave no access".into()))?.to_string();
        let seconds = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
        *held = Some((Instant::now() + Duration::from_secs(seconds), token.clone()));
        Ok(token)
    }

    async fn ask(&self, path: &str, target: &str, body: Value) -> Result<Value, StoreError> {
        let mut r = self.send(path, target, &body).await?;
        if matches!(r.status().as_u16(), 401 | 403) {
            *self.token.lock().await = None; // refused before its time: get another, once
            r = self.send(path, target, &body).await?;
        }
        match r.status() {
            s if s.is_success() => r.json().await.map_err(net),
            s if matches!(s.as_u16(), 401 | 403) => Err(StoreError::AuthExpired),
            s => Err(StoreError::Network(format!("Amazon returned {s}"))),
        }
    }

    async fn send(&self, path: &str, target: &str, body: &Value) -> Result<reqwest::Response, StoreError> {
        self
            .http
            .post(format!("{}{path}", self.ep.games))
            .header("X-Amz-Target", target)
            .header("x-amzn-token", self.access().await?)
            .header("User-Agent", "com.amazon.agslauncher.win/3.0.9202.1")
            .header("Content-Type", "application/json")
            .header("Content-Encoding", "amz-1.0")
            .body(body.to_string())
            .send()
            .await
            .map_err(net)
    }

    async fn owned(&self) -> Result<Vec<Value>, StoreError> {
        let hardware = hex::encode_upper(sha2::Sha256::digest(self.saved()?.0));
        let (mut all, mut next) = (Vec::<Value>::new(), Value::Null);
        for _ in 0..200 {
            let body = json!({ "Operation": "GetEntitlements", "clientId": "Sonic", "syncPoint": null, "nextToken": next, "maxResults": 50, "productIdFilter": null, "keyId": KEY_ID, "hardwareHash": hardware });
            let v = self.ask("/api/distribution/entitlements", ENTITLEMENTS, body).await?;
            all.extend(v["entitlements"].as_array().cloned().unwrap_or_default());
            if v["nextToken"].as_str().is_none_or(|t| t.is_empty()) {
                break;
            }
            next = v["nextToken"].clone();
        }
        let ids = all.iter().filter_map(|e| Some((e["product"]["id"].as_str()?.to_string(), e["id"].as_str()?.to_string())));
        self.entitlements.lock().unwrap().extend(ids);
        Ok(all)
    }

    async fn offer(&self, game: &GameKey) -> Result<Offer, StoreError> {
        let known = |s: &Self| s.entitlements.lock().unwrap().get(&game.id).cloned();
        if known(self).is_none() {
            self.owned().await?;
        }
        let id = known(self).ok_or_else(|| StoreError::Other("This account doesn't have this game on Amazon".into()))?;
        let v = self.ask("/api/distribution/v2/public", DOWNLOAD, json!({ "entitlementId": id, "Operation": "GetGameDownload" })).await?;
        match (v["versionId"].as_str(), v["downloadUrl"].as_str()) {
            (Some(version), Some(url)) => Ok(Offer { version: version.into(), url: url.into() }),
            _ => Err(StoreError::Other("Amazon has no download for this game".into())),
        }
    }

    /// The current version, where it is, and its files (path, size, check) with their addresses.
    #[allow(clippy::type_complexity)]
    async fn files(&self, game: &GameKey) -> Result<(Offer, Vec<(String, u64, FileCheck)>, Vec<String>), StoreError> {
        let offer = self.offer(game).await?;
        let r = self.http.get(under(&offer.url, "manifest.proto")?).timeout(Duration::from_secs(120)).send().await.and_then(|r| r.error_for_status()).map_err(net)?;
        let (mut files, mut names) = (Vec::new(), Vec::new());
        for f in read_list(&r.bytes().await.map_err(net)?)? {
            let size = u64::try_from(f.size).map_err(|_| StoreError::Corrupt("Amazon's file list has a file with no size".into()))?;
            let hash = f.hash.unwrap_or_default();
            names.push(format!("files/{}", hex::encode(&hash.value)));
            let check = if hash.algorithm == 0 { FileCheck::whole(HashAlgo::Sha256, size, hash.value) } else { FileCheck::whole(HashAlgo::SizeOnly, size, hash.value) };
            files.push((f.path.replace('\\', "/"), size, check));
        }
        Ok((offer, files, names))
    }
}

struct Addresses<'a> {
    store: &'a AmazonStore,
    game: &'a GameKey,
    base: tokio::sync::Mutex<String>,
    names: Vec<String>,
}

#[async_trait::async_trait]
impl archive::Addresses for Addresses<'_> {
    async fn address(&self, file: usize, again: bool) -> Result<String, StoreError> {
        let mut base = self.base.lock().await;
        if again {
            *base = self.store.offer(self.game).await?.url; // signed addresses run out
        }
        under(&base, &self.names[file])
    }
}

#[async_trait::async_trait]
impl Store for AmazonStore {
    fn id(&self) -> StoreId {
        StoreId::Amazon
    }

    fn account_id(&self) -> String {
        self.account_id.clone()
    }

    async fn status(&self) -> AccountStatus {
        if self.saved().is_err() { AccountStatus::NeedsReauth } else { AccountStatus::Linked { display_name: "Amazon account".into() } }
    }

    async fn logout(&self) -> Result<(), StoreError> {
        // Takes this device off the Amazon account; forgetting it here doesn't depend on that.
        if let Ok(token) = self.access().await {
            let body = json!({ "request_metadata": { "app_name": APP, "app_version": APP_VERSION } });
            let r = self.http.post(format!("{}/auth/deregister", self.ep.auth)).bearer_auth(token).json(&body).timeout(Duration::from_secs(10)).send().await;
            if !r.is_ok_and(|r| r.status().is_success()) {
                tracing::warn!("Amazon didn't confirm the sign-out; forgetting it here anyway");
            }
        }
        *self.token.lock().await = None;
        self.secrets.delete(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        let mut out: Vec<OwnedGame> = Vec::new();
        for e in self.owned().await? {
            let p = &e["product"];
            let (Some(id), Some(title)) = (p["id"].as_str(), p["title"].as_str()) else { continue };
            let key = GameKey { store: StoreId::Amazon, id: id.into() };
            let detail = &p["productDetail"];
            let art = [&detail["iconUrl"], &detail["details"]["logoUrl"], &detail["details"]["backgroundUrl1"]].into_iter().filter_map(Value::as_str).find(|u| u.starts_with("https://"));
            if out.iter().all(|o| o.key != key) {
                out.push(OwnedGame { key, title: title.into(), art_url: art.map(String::from), install_size: None, third_party_launcher: None, prerequisites: vec![] });
            }
        }
        Ok(out)
    }

    async fn install(&self, game: &GameKey, dir: &Path, progress: ProgressSink, cancel: CancellationToken) -> Result<InstalledBuild, StoreError> {
        let (offer, files, names) = self.files(game).await?;
        let from = Addresses { store: self, game, base: tokio::sync::Mutex::new(offer.url), names };
        let (plan, pieces) = archive::pieces(&self.http, &from, &offer.version, files);
        let env = EngineEnv { limiter: &self.limiter, free_space: &crate::downloads::disk::RealFreeSpace, cache_cap: crate::install::DEFAULT_CACHE_CAP };
        engine::install(&plan, dir, &pieces, progress, cancel, &env).await
    }

    async fn verify(&self, game: &GameKey, dir: &Path, progress: ProgressSink, cancel: CancellationToken) -> Result<VerifyReport, StoreError> {
        let (offer, files, names) = self.files(game).await?;
        let from = Addresses { store: self, game, base: tokio::sync::Mutex::new(offer.url), names };
        let report = engine::verify(&archive::pieces(&self.http, &from, &offer.version, files).0, dir, progress, cancel).await?;
        if !report.ok {
            crate::install::journal::forget(dir, &report.bad_files)?;
        }
        Ok(report)
    }

    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError> {
        Ok(self.offer(game).await?.version)
    }

    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError> {
        let fuel: Value = std::fs::read_to_string(dir.join("fuel.json")).ok().and_then(|t| json5::from_str(&t).ok()).unwrap_or_default();
        let main = &fuel["Main"];
        if let Some(command) = main["Command"].as_str() {
            let args = main["Args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let cwd = match main["WorkingSubdirOverride"].as_str().filter(|d| !d.is_empty()) {
                Some(d) => safe_join(dir, &d.replace('\\', "/"))?,
                None => dir.to_path_buf(),
            };
            return Ok(LaunchSpec { exe: safe_join(dir, &command.replace('\\', "/"))?, args, cwd });
        }
        let rows = games::list_by_store(&self.db.lock().unwrap(), "amazon").unwrap_or_default();
        let title = rows.into_iter().find(|g| g.store_game_id == game.id).map(|g| g.title).unwrap_or_default();
        let exe = archive::find_program(dir, &title).ok_or_else(|| StoreError::Other("WGL couldn't find this game's program in its folder".into()))?;
        Ok(LaunchSpec { cwd: exe.parent().unwrap_or(dir).to_path_buf(), exe, args: Vec::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;
    use crate::secrets::MemorySecrets;
    use wiremock::matchers::{body_partial_json, header, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn ep(server: &MockServer) -> Endpoints {
        Endpoints { auth: server.uri(), games: server.uri() }
    }

    fn store(server: &MockServer) -> AmazonStore {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set(&refresh_key("A1"), &to_secret("ABC", "refresh")).unwrap();
        AmazonStore::new(secrets, reqwest::Client::new(), "A1".into(), Arc::new(Mutex::new(open_in_memory().unwrap())), Arc::new(RateLimiter::new(None)), ep(server))
    }

    async fn with_access(server: &MockServer) {
        Mock::given(path("/auth/token")).and(body_partial_json(json!({"source_token": "refresh"}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "acc", "expires_in": 3600}))).expect(1).mount(server).await;
    }

    #[test]
    fn the_sign_in_page_is_for_a_new_device_and_the_code_only_comes_from_amazon() {
        let (a, b) = (Attempt::new(), Attempt::new());
        assert_ne!(a.serial, b.serial);
        let q: HashMap<_, _> = a.url().query_pairs().into_owned().collect();
        assert_eq!(q["openid.oa2.client_id"], format!("device:{}", hex::encode(format!("{}#A2UMVHOX7UP4V7", a.serial))));
        assert_eq!(q["openid.oa2.code_challenge"], URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&a.verifier)));
        let code = |u: &str| code_from_redirect(&u.parse().unwrap());
        assert_eq!(code("https://www.amazon.com/?openid.oa2.authorization_code=XY&x=1").as_deref(), Some("XY"));
        for other in ["https://www.amazon.com/", "https://evil.com/?openid.oa2.authorization_code=XY", "https://notamazon.com/?openid.oa2.authorization_code=XY", "http://www.amazon.com/?openid.oa2.authorization_code=XY"] {
            assert_eq!(code(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn trades_the_code_for_a_sign_in() {
        let server = MockServer::start().await;
        let a = Attempt::new();
        Mock::given(path("/auth/register"))
            .and(body_partial_json(json!({"auth_data": {"authorization_code": "XY", "code_verifier": a.verifier}, "registration_data": {"device_serial": a.serial}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response": {"success": {"extensions": {"customer_info": {"given_name": "Ed", "user_id": "A1"}}, "tokens": {"bearer": {"access_token": "x", "refresh_token": "R"}}}}})))
            .mount(&server)
            .await;
        let s = sign_in(&reqwest::Client::new(), &ep(&server), &a, "XY").await.unwrap();
        assert_eq!((s.account_id.as_str(), s.name.as_str(), s.secret), ("A1", "Ed", format!("{}\nR", a.serial)));
        assert!(sign_in(&reqwest::Client::new(), &ep(&server), &a, "wrong").await.is_err());
    }

    fn packed_list(files: &[(&str, &[u8])], xz: bool) -> Vec<u8> {
        let files = files.iter().map(|(p, d)| list::File { path: p.to_string(), size: d.len() as i64, hash: Some(list::Hash { algorithm: 0, value: sha2::Sha256::digest(d).to_vec() }) }).collect();
        let body = list::Manifest { packages: vec![list::Package { files }] }.encode_to_vec();
        let mut packed = Vec::new();
        if xz { lzma_rs::xz_compress(&mut &body[..], &mut packed).unwrap() } else { lzma_rs::lzma_compress(&mut &body[..], &mut packed).unwrap() }
        let head = list::Header { compression: Some(list::Compression { algorithm: 1 }) }.encode_to_vec();
        [&(head.len() as u32).to_be_bytes()[..], &head, &packed].concat()
    }

    #[test]
    fn reads_file_lists_however_they_are_packed_and_refuses_junk() {
        for xz in [true, false] {
            assert_eq!(read_list(&packed_list(&[("a\\b.txt", b"hi")], xz)).unwrap()[0].path, "a\\b.txt");
        }
        for junk in [&b""[..], &[0, 0, 0, 200, 1], &[0, 0, 0, 0]] {
            assert!(read_list(junk).is_err());
        }
    }

    #[tokio::test]
    async fn lists_installs_checks_and_starts_a_game() {
        let server = MockServer::start().await;
        with_access(&server).await;
        let e = |id: &str, title: &str| json!({"id": format!("ent-{id}"), "product": {"id": id, "title": title, "productDetail": {"iconUrl": "https://x/i.png"}}});
        Mock::given(header("X-Amz-Target", ENTITLEMENTS)).and(header("x-amzn-token", "acc")).and(body_partial_json(json!({"nextToken": "2"}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"entitlements": [e("p2", "Two"), e("p1", "One")]}))).mount(&server).await;
        Mock::given(header("X-Amz-Target", ENTITLEMENTS)).and(body_partial_json(json!({"hardwareHash": hex::encode_upper(sha2::Sha256::digest("ABC"))}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"entitlements": [e("p1", "One")], "nextToken": "2"}))).with_priority(9).mount(&server).await;
        let fuel = b"{ // comment\n \"SchemaVersion\": \"2\", \"Main\": { \"Command\": \"bin\\\\game.exe\", \"Args\": [\"-w\"], }, }";
        let files: [(&str, &[u8]); 3] = [("fuel.json", fuel), ("bin\\game.exe", b"MZ"), ("empty", b"")];
        Mock::given(header("X-Amz-Target", DOWNLOAD)).and(body_partial_json(json!({"entitlementId": "ent-p1"}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"versionId": "v9", "downloadUrl": format!("{}/dl/9?sig=1", server.uri())}))).mount(&server).await;
        Mock::given(path("/dl/9/manifest.proto")).and(wiremock::matchers::query_param("sig", "1")).respond_with(ResponseTemplate::new(200).set_body_bytes(packed_list(&files, true))).mount(&server).await;
        for (_, data) in files {
            Mock::given(path(format!("/dl/9/files/{}", hex::encode(sha2::Sha256::digest(data))))).respond_with(ResponseTemplate::new(200).set_body_bytes(data)).mount(&server).await;
        }
        let (s, dir) = (store(&server), tempfile::tempdir().unwrap());
        assert_eq!(s.fetch_library().await.unwrap().iter().map(|g| g.title.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
        let game = GameKey { store: StoreId::Amazon, id: "p1".into() };
        let sink = || tokio::sync::watch::channel(Default::default()).0;
        assert_eq!(s.install(&game, dir.path(), sink(), CancellationToken::new()).await.unwrap().build, "v9");
        assert!(s.verify(&game, dir.path(), sink(), CancellationToken::new()).await.unwrap().ok);
        let spec = s.launch_spec(&game, dir.path()).await.unwrap();
        assert!(spec.exe.is_file());
        assert_eq!((spec.args, spec.cwd), (vec!["-w".to_string()], dir.path().to_path_buf()));
        std::fs::write(dir.path().join("bin/game.exe"), b"XX").unwrap();
        assert_eq!(s.verify(&game, dir.path(), sink(), CancellationToken::new()).await.unwrap().bad_files, ["bin/game.exe"]);
    }

    #[tokio::test]
    async fn a_rejected_token_means_sign_in_again() {
        let server = MockServer::start().await;
        Mock::given(path("/auth/token")).respond_with(ResponseTemplate::new(400)).mount(&server).await;
        let s = store(&server);
        assert_eq!(s.fetch_library().await, Err(StoreError::AuthExpired));
        assert_eq!(s.status().await, AccountStatus::NeedsReauth);
    }

    #[tokio::test]
    async fn a_refused_access_token_is_replaced_once() {
        let server = MockServer::start().await;
        let token = |t: &str| ResponseTemplate::new(200).set_body_json(json!({"access_token": t, "expires_in": 3600}));
        Mock::given(path("/auth/token")).respond_with(token("old")).up_to_n_times(1).mount(&server).await;
        Mock::given(path("/auth/token")).respond_with(token("new")).with_priority(9).mount(&server).await;
        Mock::given(header("x-amzn-token", "new")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"entitlements": []}))).mount(&server).await;
        Mock::given(header("x-amzn-token", "old")).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        assert_eq!(store(&server).fetch_library().await, Ok(vec![]));
    }
}
