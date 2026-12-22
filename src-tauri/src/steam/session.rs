//! The connection to Steam: signs in with a saved token and asks for what WGL needs. Opened when
//! something asks, kept alive while in use, closed after five quiet minutes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use prost::Message;
use steamroom::cdn::{CdnClient, CdnServerPool};
use steamroom::client::msg::ClientMsg;
use steamroom::client::{multi::unpack_multi, IncomingMsg, LoggedIn, Ready, SteamClient, PROTOCOL_VERSION};
use steamroom::connection::{CmServer, Protocol};
use steamroom::depot::chunk::process_chunk;
use steamroom::depot::manifest::DepotManifest;
use steamroom::depot::{CellId, ChunkId, DepotId, DepotKey, ManifestId};
use steamroom::enums::EResultError;
use steamroom::error::ConnectionError;
use steamroom::generated as pb;
use steamroom::messages::header::PacketHeader;
use steamroom::messages::EMsg;
use steamroom::transport::websocket::WebSocketTransport;
use tokio::sync::Mutex;

use super::app::{App, Depot};
use super::refresh_key;
use super::token::Saved;
use crate::secrets::SecretStore;
use crate::store::StoreError;

const ANSWER_WITHIN: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(9);
const QUIET: Duration = Duration::from_secs(300);
/// Bigger batches of app details can take Steam longer than `ANSWER_WITHIN`.
const APPS_AT_ONCE: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owned {
    pub id: u32,
    pub name: String,
}

/// What the store asks of Steam (tests use a stand-in).
#[async_trait::async_trait]
pub trait SteamApi: Send + Sync {
    /// The games the account owns, and free ones it has played.
    async fn owned(&self) -> Result<Vec<Owned>, StoreError>;
    async fn apps(&self, ids: &[u32]) -> Result<Vec<App>, StoreError>;
    async fn manifest(&self, depot: &Depot) -> Result<(DepotManifest, DepotKey), StoreError>;
    /// One piece of a depot as sent: still encrypted and packed.
    async fn piece(&self, depot: u32, id: &ChunkId) -> Result<Vec<u8>, StoreError>;
    /// Decrypts and unpacks a piece, and checks it.
    fn unpack(&self, raw: &[u8], key: &DepotKey, size: u32, checksum: u32) -> Result<Vec<u8>, StoreError> {
        process_chunk(raw, key, size, checksum).map_err(|e| StoreError::Corrupt(format!("a piece of the download: {e}")))
    }
    /// Asks Steam to cancel the saved sign-in.
    async fn sign_out(&self) -> Result<(), StoreError>;
}

fn network(e: impl std::fmt::Display) -> StoreError {
    StoreError::Network(format!("Steam: {e}"))
}

pub(super) fn steam_err(e: steamroom::Error) -> StoreError {
    use EResultError::*;
    match e {
        steamroom::Error::Connection(ConnectionError::LogonFailed(InvalidPassword | AccessDenied | Expired | Revoked | InvalidSteamID | AccountNotFound)) => StoreError::AuthExpired,
        steamroom::Error::Http(e) => network(e.without_url()),
        e => network(e),
    }
}

/// Connects to one of Steam's servers, before signing in.
pub(super) async fn connect() -> Result<SteamClient<Ready>, StoreError> {
    // Two parts of WGL bring different encryption backends, and rustls panics unless one is picked.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let servers = CmServer::fetch().await.map_err(steam_err)?;
    let mut last = network("no server answered");
    for s in servers.iter().filter(|s| s.protocol == Protocol::WebSocket).take(4) {
        let attempt = async {
            let (client, _) = SteamClient::connect_ws(WebSocketTransport::connect(s).await?).await?;
            client.prepare().await
        };
        match tokio::time::timeout(Duration::from_secs(10), attempt).await {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(e)) => last = steam_err(e),
            Err(_) => {}
        }
    }
    Err(last)
}

/// A signed-in connection.
struct Live {
    client: SteamClient<LoggedIn>,
    steam_id: u64,
    session: i32,
    cell: u32,
    next_job: u64,
    /// Messages that arrived packed together and haven't been looked at yet.
    waiting: VecDeque<IncomingMsg>,
    used: Instant,
}

enum Ask<'a> {
    Service(&'a str),
    /// A plain message, the kind of reply to wait for, and whether that reply says more follow.
    Message(EMsg, EMsg, fn(&[u8]) -> bool),
}

impl Live {
    async fn sign_in(client: SteamClient<Ready>, saved: Option<&Saved>) -> Result<Live, StoreError> {
        // Tells this sign-in apart from the user's other Steam sessions, which would otherwise end.
        let login_id = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), "wgl") as u32;
        let logon = pb::CMsgClientLogon {
            protocol_version: Some(PROTOCOL_VERSION),
            cell_id: Some(0),
            client_os_type: Some(20), // Windows 11
            obfuscated_private_ip: Some(pb::CMsgIpAddress { ip: Some(pb::c_msg_ip_address::Ip::V4(login_id)) }),
            account_name: saved.map(|s| s.name.clone()),
            access_token: saved.map(|s| s.token.clone()), // Steam's name for this field; it takes the refresh token
            ..Default::default()
        }
        .encode_to_vec();
        let mut msg = ClientMsg::with_body(EMsg::CLIENT_LOGON, &logon);
        // Public universe; an ordinary account (desktop session), or an anonymous one.
        msg.header.steamid = Some(1 << 56 | if saved.is_some() { 1 << 52 | 1 << 32 } else { 10 << 52 });
        msg.header.client_sessionid = Some(0);
        let (client, first) = tokio::time::timeout(ANSWER_WITHIN, client.login(msg)).await.map_err(|_| network("no answer to sign-in"))?.map_err(steam_err)?;
        let answer = pb::CMsgClientLogonResponse::decode(&*first.body).map_err(network)?;
        Ok(Live {
            client,
            steam_id: first.header.steamid.unwrap_or_default(),
            session: first.header.client_sessionid.unwrap_or_default(),
            cell: answer.cell_id.unwrap_or_default(),
            next_job: 1 << 32, // clear of the ids the library itself hands out
            waiting: VecDeque::new(),
            used: Instant::now(),
        })
    }

    async fn next(&mut self) -> Result<IncomingMsg, StoreError> {
        loop {
            if let Some(m) = self.waiting.pop_front() {
                return Ok(m);
            }
            let m = self.client.recv_msg().await.map_err(steam_err)?;
            if m.emsg != EMsg::MULTI {
                return Ok(m);
            }
            for part in unpack_multi(&m.body).map_err(steam_err)? {
                if let PacketHeader::Protobuf { header, body } = PacketHeader::parse(&part).map_err(network)? {
                    self.waiting.push_back(IncomingMsg { emsg: header.emsg, is_protobuf: true, header: header.decode_header().unwrap_or_default(), body });
                }
            }
        }
    }

    /// Sends a request and gathers its reply (several when Steam splits it).
    async fn ask(&mut self, ask: &Ask<'_>, body: &[u8]) -> Result<Vec<Vec<u8>>, StoreError> {
        self.next_job += 1;
        let job = self.next_job;
        let mut msg = ClientMsg::with_body(match ask { Ask::Service(_) => EMsg::SERVICE_METHOD_CALL_FROM_CLIENT, Ask::Message(send, ..) => *send }, body);
        msg.header.steamid = Some(self.steam_id);
        msg.header.client_sessionid = Some(self.session);
        msg.header.jobid_source = Some(job);
        if let Ask::Service(name) = ask {
            msg.header.target_job_name = Some(name.to_string());
        }
        self.client.send_msg(&msg).await.map_err(steam_err)?;
        let mut replies = Vec::new();
        loop {
            let m = self.next().await?;
            if m.emsg == EMsg::CLIENT_LOGGED_OFF {
                return Err(network("signed off"));
            }
            let mine = m.header.jobid_target == Some(job);
            match ask {
                Ask::Service(_) if mine && m.emsg == EMsg::SERVICE_METHOD_RESPONSE => {
                    if let Some(code) = m.header.eresult.filter(|c| *c != 1) {
                        return Err(StoreError::Other(format!("Steam refused: {:?}", EResultError::from_code(code))));
                    }
                    return Ok(vec![m.body.to_vec()]);
                }
                Ask::Message(_, reply, more) if mine && m.emsg == *reply => {
                    let last = !more(&m.body);
                    replies.push(m.body.to_vec());
                    if last {
                        return Ok(replies);
                    }
                }
                _ => {}
            }
        }
    }
}

pub struct Session {
    secrets: Arc<dyn SecretStore>,
    /// Empty for an anonymous session (tests against the real Steam).
    account_id: String,
    live: Arc<Mutex<Option<Live>>>,
    cdn: tokio::sync::OnceCell<(CdnClient, CdnServerPool)>,
}

impl Session {
    pub fn new(secrets: Arc<dyn SecretStore>, account_id: String) -> Session {
        Session { secrets, account_id, live: Arc::default(), cdn: tokio::sync::OnceCell::new() }
    }

    fn saved(&self) -> Result<Option<Saved>, StoreError> {
        if self.account_id.is_empty() {
            return Ok(None);
        }
        let secret = self.secrets.get(&refresh_key(&self.account_id)).map_err(|e| StoreError::Other(e.to_string()))?;
        secret.as_deref().and_then(Saved::parse).map(Some).ok_or(StoreError::AuthExpired)
    }

    async fn open(&self) -> Result<Live, StoreError> {
        let saved = self.saved()?;
        let mut live = match Live::sign_in(connect().await?, saved.as_ref()).await {
            Ok(live) => live,
            Err(StoreError::AuthExpired) => {
                let _ = self.secrets.delete(&refresh_key(&self.account_id));
                return Err(StoreError::AuthExpired);
            }
            Err(e) => return Err(e),
        };
        if let Some(s) = saved.filter(|s| s.should_renew(crate::db::now_unix() as u64)) {
            self.renew(&mut live, s).await;
        }
        let held = Arc::downgrade(&self.live);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let Some(held) = held.upgrade() else { return };
                let mut held = held.lock().await;
                let Some(live) = held.as_ref() else { return };
                if live.used.elapsed() > QUIET || live.client.send_heartbeat().await.is_err() {
                    *held = None;
                    return;
                }
            }
        });
        Ok(live)
    }

    /// Swaps the saved token for a fresh one if Steam offers it. Not getting one is fine until the
    /// old one runs out.
    async fn renew(&self, live: &mut Live, saved: Saved) {
        let req = pb::CAuthenticationAccessTokenGenerateForAppRequest { refresh_token: Some(saved.token), steamid: Some(live.steam_id), renewal_type: Some(1) };
        let answer = tokio::time::timeout(ANSWER_WITHIN, live.ask(&Ask::Service("Authentication.GenerateAccessTokenForApp#1"), &req.encode_to_vec())).await;
        let token = answer.ok().and_then(Result::ok).and_then(|r| pb::CAuthenticationAccessTokenGenerateForAppResponse::decode(&*r[0]).ok()?.refresh_token).filter(|t| !t.is_empty());
        match token {
            Some(token) => match self.secrets.set(&refresh_key(&self.account_id), &Saved { name: saved.name, token }.to_secret()) {
                Ok(()) => tracing::info!("renewed a Steam sign-in"),
                Err(e) => tracing::warn!(error = %e, "couldn't save a renewed Steam sign-in"),
            },
            None => tracing::info!("Steam didn't renew a sign-in this time"),
        }
    }

    /// Asks over the open connection, opening it first and trying again when it has gone.
    async fn ask(&self, ask: Ask<'_>, body: Vec<u8>) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut held = self.live.lock().await;
        let mut wait = Duration::from_secs(1);
        for left in (0..3).rev() {
            let result = async {
                if held.is_none() {
                    *held = Some(self.open().await?);
                }
                let live = held.as_mut().ok_or_else(|| network("not connected"))?;
                live.used = Instant::now();
                tokio::time::timeout(ANSWER_WITHIN, live.ask(&ask, &body)).await.map_err(|_| network("no answer"))?
            }
            .await;
            match result {
                Err(StoreError::Network(e)) => {
                    *held = None;
                    if left == 0 {
                        return Err(StoreError::Network(e));
                    }
                    tracing::info!(error = %e, "trying Steam again");
                    tokio::time::sleep(wait).await;
                    wait *= 3;
                }
                done => return done,
            }
        }
        Err(network("no answer"))
    }

    async fn service<R: Message + Default>(&self, name: &str, req: impl Message) -> Result<R, StoreError> {
        let replies = self.ask(Ask::Service(name), req.encode_to_vec()).await?;
        R::decode(&*replies[0]).map_err(network)
    }

    async fn cdn(&self) -> Result<&(CdnClient, CdnServerPool), StoreError> {
        self.cdn
            .get_or_try_init(|| async {
                let mut held = self.live.lock().await;
                let live = held.as_mut().ok_or_else(|| network("not connected"))?;
                let ask = live.client.get_cdn_servers(CellId(live.cell), Some(20));
                let mut servers = tokio::time::timeout(ANSWER_WITHIN, ask).await.map_err(|_| network("no answer"))?.map_err(steam_err)?;
                servers.retain(|s| s.https);
                if servers.is_empty() {
                    return Err(network("gave no download servers"));
                }
                Ok((CdnClient::new().map_err(steam_err)?, CdnServerPool::new(servers)))
            })
            .await
    }

    /// The account's public name.
    pub async fn persona(&self, steam_id: u64) -> Result<Option<String>, StoreError> {
        let r: pb::CPlayerGetPlayerLinkDetailsResponse = self.service("Player.GetPlayerLinkDetails#1", pb::CPlayerGetPlayerLinkDetailsRequest { steamids: vec![steam_id] }).await?;
        Ok(r.accounts.into_iter().find_map(|a| a.public_data?.persona_name).filter(|n| !n.is_empty()))
    }

    async fn some_apps(&self, ids: &[u32]) -> Result<Vec<App>, StoreError> {
        let req = pb::CMsgClientPicsAccessTokenRequest { appids: ids.to_vec(), ..Default::default() };
        let tokens = self.ask(Ask::Message(EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST, EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE, |_| false), req.encode_to_vec()).await?;
        let tokens = pb::CMsgClientPicsAccessTokenResponse::decode(&*tokens[0]).map_err(network)?;
        let token = |id: u32| tokens.app_access_tokens.iter().find(|t| t.appid == Some(id)).and_then(|t| t.access_token);
        let req = pb::CMsgClientPicsProductInfoRequest {
            apps: ids.iter().map(|&id| pb::c_msg_client_pics_product_info_request::AppInfo { appid: Some(id), access_token: token(id), ..Default::default() }).collect(),
            meta_data_only: Some(false),
            ..Default::default()
        };
        let more = |b: &[u8]| pb::CMsgClientPicsProductInfoResponse::decode(b).is_ok_and(|r| r.response_pending());
        let replies = self.ask(Ask::Message(EMsg::CLIENT_PICS_PRODUCT_INFO_REQUEST, EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE, more), req.encode_to_vec()).await?;
        let mut apps = Vec::new();
        for r in replies {
            for a in pb::CMsgClientPicsProductInfoResponse::decode(&*r).map_err(network)?.apps {
                let id = a.appid.unwrap_or_default();
                match App::parse(id, &a.buffer.unwrap_or_default()) {
                    Ok(app) => apps.push(app),
                    Err(e) => tracing::warn!(app = id, error = %e, "couldn't read a Steam game's details"),
                }
            }
        }
        Ok(apps)
    }
}

#[async_trait::async_trait]
impl SteamApi for Session {
    async fn owned(&self) -> Result<Vec<Owned>, StoreError> {
        let req = pb::CPlayerGetOwnedGamesRequest {
            steamid: self.account_id.parse().ok(),
            include_appinfo: Some(true),
            include_played_free_games: Some(true),
            skip_unvetted_apps: Some(false),
            language: Some("english".into()),
            ..Default::default()
        };
        let r: pb::CPlayerGetOwnedGamesResponse = self.service("Player.GetOwnedGames#1", req).await?;
        Ok(r.games.into_iter().filter_map(|g| Some(Owned { id: g.appid?.try_into().ok()?, name: g.name.unwrap_or_default() })).collect())
    }

    async fn apps(&self, ids: &[u32]) -> Result<Vec<App>, StoreError> {
        let mut apps = Vec::new();
        for some in ids.chunks(APPS_AT_ONCE) {
            apps.extend(self.some_apps(some).await?);
        }
        Ok(apps)
    }

    async fn manifest(&self, depot: &Depot) -> Result<(DepotManifest, DepotKey), StoreError> {
        let req = pb::CMsgClientGetDepotDecryptionKey { depot_id: Some(depot.id), app_id: Some(depot.app) };
        let r = self.ask(Ask::Message(EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY, EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE, |_| false), req.encode_to_vec()).await?;
        let key = pb::CMsgClientGetDepotDecryptionKeyResponse::decode(&*r[0]).map_err(network)?.depot_encryption_key.and_then(|k| <[u8; 32]>::try_from(k).ok());
        let key = DepotKey(key.ok_or_else(|| StoreError::Other("Steam won't give this account the game's files".into()))?);
        let req = pb::CContentServerDirectoryGetManifestRequestCodeRequest { app_id: Some(depot.app), depot_id: Some(depot.id), manifest_id: Some(depot.manifest), app_branch: Some("public".into()), ..Default::default() };
        let code: pb::CContentServerDirectoryGetManifestRequestCodeResponse = self.service("ContentServerDirectory.GetManifestRequestCode#1", req).await?;
        let (cdn, pool) = self.cdn().await?;
        let fetch = cdn.download_manifest_pooled(pool, DepotId(depot.id), ManifestId(depot.manifest), code.manifest_request_code.unwrap_or_default(), None);
        let packed = tokio::time::timeout(Duration::from_secs(120), fetch).await.map_err(|_| network("a file list took too long"))?.map_err(steam_err)?;
        let corrupt = |e: &dyn std::fmt::Display| StoreError::Corrupt(format!("Steam's file list: {e}"));
        let mut raw = Vec::new();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&packed[..])).map_err(|e| corrupt(&e))?;
        std::io::Read::read_to_end(&mut zip.by_index(0).map_err(|e| corrupt(&e))?, &mut raw).map_err(|e| corrupt(&e))?;
        let mut m = DepotManifest::parse(&raw).map_err(|e| corrupt(&e))?;
        if m.filenames_encrypted {
            m.decrypt_filenames(&key).map_err(|e| corrupt(&e))?;
        }
        Ok((m, key))
    }

    async fn piece(&self, depot: u32, id: &ChunkId) -> Result<Vec<u8>, StoreError> {
        let (cdn, pool) = self.cdn().await?;
        let mut last = network("no download server answered");
        for _ in 0..6 {
            let (server, wait) = pool.pick();
            tokio::time::sleep(wait).await;
            match tokio::time::timeout(Duration::from_secs(60), cdn.download_chunk(server, DepotId(depot), id, None)).await {
                Ok(Ok(bytes)) => {
                    pool.report_success(server);
                    return Ok(bytes.to_vec());
                }
                Ok(Err(e)) => {
                    let after = match &e {
                        steamroom::Error::CdnStatus { retry_after, .. } => retry_after.map(Duration::from_secs),
                        _ => None,
                    };
                    pool.report_failure(server, after);
                    last = steam_err(e);
                }
                Err(_) => {
                    pool.report_failure(server, None);
                    last = network("a download server stopped answering");
                }
            }
        }
        Err(last)
    }

    async fn sign_out(&self) -> Result<(), StoreError> {
        let Some(saved) = self.saved()? else { return Ok(()) };
        let req = pb::CAuthenticationTokenRevokeRequest { token: Some(saved.token), revoke_action: Some(1) };
        let result = self.service::<pb::CAuthenticationTokenRevokeResponse>("Authentication.RevokeToken#1", req).await.map(drop);
        *self.live.lock().await = None;
        result
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;

    fn anonymous() -> Session {
        Session::new(Arc::new(MemorySecrets::default()), String::new())
    }

    #[tokio::test]
    #[ignore = "asks the real Steam"]
    async fn reads_real_games_and_a_real_file() {
        let s = anonymous();
        let ids: Vec<u32> = [383870, 413150, 620, 304930, 105600, 730, 440, 570, 1091500, 1245620, 292030, 1174180].into();
        let apps = s.apps(&ids).await.unwrap();
        for a in &apps {
            println!("{} | {} | {} depots, {:.1} GB, build {} | {:?} | {:?}", a.id, a.name, a.depots.len(), a.size as f64 / 1e9, a.build, a.launch, a.third_party);
        }
        assert_eq!(apps.len(), ids.len());
        assert!(apps.iter().all(|a| a.playable_kind && a.launch.is_some() && !a.depots.is_empty() && !a.build.is_empty() && a.art.is_some()));
        let (m, _) = s.manifest(&Depot { id: 1004, app: 1007, manifest: s.apps(&[1007]).await.unwrap()[0].depots[0].manifest }).await.unwrap();
        assert!(m.files.iter().any(|f| f.filename == "steamclient64.dll"), "{:?}", m.files);
    }

    #[tokio::test]
    #[ignore = "asks the real Steam"]
    async fn a_token_steam_rejects_means_sign_in_again() {
        let secrets = Arc::new(MemorySecrets::default());
        secrets.set(&refresh_key("76561197960287930"), "nobody\nnot-a-token").unwrap();
        let s = Session::new(secrets.clone(), "76561197960287930".into());
        assert_eq!(s.owned().await, Err(StoreError::AuthExpired));
        assert_eq!(secrets.get(&refresh_key("76561197960287930")).unwrap(), None);
    }
}
