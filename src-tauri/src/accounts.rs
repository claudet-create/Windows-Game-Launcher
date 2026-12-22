//! Linked accounts: the registry holding one store instance per linked account, and the
//! one-time migration of the pre-accounts Epic sign-in.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};

use crate::db::accounts::{self, AccountRow};
use crate::db::{games, now_unix};
use crate::downloads::RateLimiter;
use crate::epic::{AccountIdChanged, EpicEndpoints, EpicStore};
use crate::gog::{GogEndpoints, GogStore};
use crate::secrets::SecretStore;
use crate::amazon::{self, AmazonStore};
use crate::itch::{self, ItchStore};
use crate::steam::{signin::SignedIn, SteamStore};
use crate::store::{AccountStatus, GameKey, Store, StoreError, StoreId, StoreResolver};

fn refresh_key(store: StoreId, account_id: &str) -> String {
    format!("{}/{account_id}/refresh_token", store.as_str())
}

/// Every linked account, each as its own `Store`. Downloads and launches pick a store through
/// `store_for` (the installing account first, then any other owner).
pub struct AccountRegistry {
    db: Arc<Mutex<Connection>>,
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    limiter: Arc<RateLimiter>,
    epic_endpoints: EpicEndpoints,
    gog_endpoints: GogEndpoints,
    stores: Mutex<Vec<Arc<dyn Store>>>,
    /// Games the user added themselves; not an account, but started the same way.
    local: Option<Arc<crate::local::LocalGames>>,
    /// Accounts whose sign-in was rejected ("Sign in again"); skipped by `store_for` when another
    /// owner can be used.
    reauth: Arc<Mutex<HashSet<(StoreId, String)>>>,
    /// Held while a library result is applied (`while_linked`) and while `remove` clears an
    /// account's ownership, so a late fetch result can't re-add a removed account as an owner.
    sync_lock: Mutex<()>,
}

impl AccountRegistry {
    pub fn new(
        db: Arc<Mutex<Connection>>,
        secrets: Arc<dyn SecretStore>,
        http: reqwest::Client,
        limiter: Arc<RateLimiter>,
    ) -> Self {
        AccountRegistry {
            db,
            secrets,
            http,
            limiter,
            epic_endpoints: EpicEndpoints::default(),
            gog_endpoints: GogEndpoints::default(),
            stores: Mutex::new(Vec::new()),
            local: None,
            reauth: Arc::new(Mutex::new(HashSet::new())),
            sync_lock: Mutex::new(()),
        }
    }

    /// Runs `f` only if the account is still linked; `None` if it isn't. Never overlaps with
    /// `remove` clearing an account's ownership. `f` must not await (it holds a lock).
    pub fn while_linked<R>(&self, store: StoreId, account_id: &str, f: impl FnOnce() -> R) -> Option<R> {
        let _guard = self.sync_lock.lock().unwrap();
        self.store(store, account_id)?;
        Some(f())
    }

    pub fn with_local(mut self, local: Arc<crate::local::LocalGames>) -> Self {
        self.local = Some(local);
        self
    }

    /// Points every Epic store this registry builds at other servers (tests).
    pub fn with_epic_endpoints(mut self, ep: EpicEndpoints) -> Self {
        self.epic_endpoints = ep;
        self
    }

    /// Points every GOG store this registry builds at other servers (tests).
    pub fn with_gog_endpoints(mut self, ep: GogEndpoints) -> Self {
        self.gog_endpoints = ep;
        self
    }

    /// A registry holding exactly `stores` (tests).
    #[cfg(test)]
    pub fn with_stores(db: Arc<Mutex<Connection>>, stores: Vec<Arc<dyn Store>>) -> Arc<Self> {
        let reg = AccountRegistry::new(
            db,
            Arc::new(crate::secrets::MemorySecrets::default()),
            reqwest::Client::new(),
            Arc::new(RateLimiter::new(None)),
        );
        *reg.stores.lock().unwrap() = stores;
        Arc::new(reg)
    }

    fn build(&self, store: StoreId, account_id: &str) -> Option<Arc<dyn Store>> {
        match store {
            StoreId::Epic => {
                let db = self.db.clone();
                let reauth = self.reauth.clone();
                let rename: AccountIdChanged = Arc::new(move |from: &str, to: &str| {
                    accounts::rename(&db.lock().unwrap(), "epic", from, to).map_err(|e| e.to_string())?;
                    let mut r = reauth.lock().unwrap();
                    if r.remove(&(StoreId::Epic, from.to_string())) {
                        r.insert((StoreId::Epic, to.to_string()));
                    }
                    tracing::info!("epic account renamed to its real id");
                    Ok(())
                });
                let s = EpicStore::with_endpoints(
                    self.secrets.clone(),
                    self.http.clone(),
                    account_id.to_string(),
                    self.epic_endpoints.clone(),
                )
                .with_limiter(self.limiter.clone())
                .with_db(self.db.clone())
                .with_on_account_id(rename);
                Some(Arc::new(s))
            }
            StoreId::Gog => {
                let s = GogStore::with_endpoints(
                    self.secrets.clone(),
                    self.http.clone(),
                    account_id.to_string(),
                    self.gog_endpoints.clone(),
                )
                .with_limiter(self.limiter.clone())
                .with_db(self.db.clone());
                Some(Arc::new(s))
            }
            StoreId::Steam => {
                let s = SteamStore::new(self.secrets.clone(), self.http.clone(), account_id.to_string(), self.db.clone(), self.limiter.clone());
                Some(Arc::new(s))
            }
            StoreId::Itch => Some(Arc::new(ItchStore::new(self.secrets.clone(), self.http.clone(), account_id.to_string(), self.db.clone(), self.limiter.clone()))),
            StoreId::Amazon => Some(Arc::new(AmazonStore::new(self.secrets.clone(), self.http.clone(), account_id.to_string(), self.db.clone(), self.limiter.clone(), Default::default()))),
            StoreId::Local => None,
        }
    }

    fn has_token(&self, store: StoreId, account_id: &str) -> bool {
        self.secrets.get(&refresh_key(store, account_id)).ok().flatten().is_some()
    }

    /// Builds one store per `accounts` row (replacing any loaded before). An account whose
    /// refresh token is gone starts as "Sign in again".
    pub fn load(&self) {
        let rows = match accounts::list(&self.db.lock().unwrap()) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "couldn't read linked accounts");
                Vec::new()
            }
        };
        let mut built = Vec::new();
        for row in rows {
            let Some(store) = StoreId::parse(&row.store) else { continue };
            let Some(s) = self.build(store, &row.account_id) else { continue };
            self.set_needs_reauth(store, &row.account_id, !self.has_token(store, &row.account_id));
            built.push(s);
        }
        *self.stores.lock().unwrap() = built;
    }

    /// Every linked account's store, in the order the accounts were added.
    pub fn stores(&self) -> Vec<Arc<dyn Store>> {
        self.stores.lock().unwrap().clone()
    }

    pub fn store(&self, store: StoreId, account_id: &str) -> Option<Arc<dyn Store>> {
        self.stores.lock().unwrap().iter().find(|s| s.id() == store && s.account_id() == account_id).cloned()
    }

    pub fn needs_reauth(&self, store: StoreId, account_id: &str) -> bool {
        self.reauth.lock().unwrap().contains(&(store, account_id.to_string()))
    }

    pub fn set_needs_reauth(&self, store: StoreId, account_id: &str, needs: bool) {
        let mut r = self.reauth.lock().unwrap();
        if needs {
            r.insert((store, account_id.to_string()));
        } else {
            r.remove(&(store, account_id.to_string()));
        }
    }

    /// The store to use for `game`: the preferred account if it is linked and not expired, else
    /// the first-linked owner that is, else the preferred or first-linked owner anyway (so the
    /// error says "Sign in again"). `None` when no linked account owns it.
    pub fn store_for(&self, game: &GameKey, preferred: Option<&str>) -> Option<Arc<dyn Store>> {
        if game.store == StoreId::Local {
            return self.local.clone().map(|l| l as Arc<dyn Store>);
        }
        let owners = games::list_by_store(&self.db.lock().unwrap(), game.store.as_str())
            .unwrap_or_default()
            .into_iter()
            .find(|g| g.store_game_id == game.id)
            .map(|g| g.owners)
            .unwrap_or_default();
        // Owners in link order (`stores()` follows the order accounts were added).
        let linked_owners: Vec<Arc<dyn Store>> = self
            .stores()
            .into_iter()
            .filter(|s| s.id() == game.store && owners.contains(&s.account_id()))
            .collect();
        let usable = |s: &Arc<dyn Store>| !self.needs_reauth(game.store, &s.account_id());
        let preferred = preferred.and_then(|p| self.store(game.store, p));
        preferred
            .clone()
            .filter(usable)
            .or_else(|| linked_owners.iter().find(|s| usable(s)).cloned())
            .or(preferred)
            .or_else(|| linked_owners.first().cloned())
    }

    /// `store_for` as a resolver for the download and launch managers.
    pub fn resolver(self: &Arc<Self>) -> StoreResolver {
        let reg = self.clone();
        Arc::new(move |game: &GameKey, preferred: Option<&str>| reg.store_for(game, preferred))
    }

    /// Records a linked account and returns its store. Adding an account that is already linked
    /// returns its existing store and refreshes its name.
    pub fn add(&self, store: StoreId, account_id: &str, display_name: &str) -> Result<Arc<dyn Store>, StoreError> {
        let existing = self.store(store, account_id);
        let s = match existing.clone() {
            Some(s) => s,
            None => self
                .build(store, account_id)
                .ok_or_else(|| StoreError::Other(format!("{} accounts aren't supported yet", store.display_name())))?,
        };
        accounts::upsert(
            &self.db.lock().unwrap(),
            &AccountRow {
                store: store.as_str().into(),
                account_id: account_id.into(),
                display_name: display_name.into(),
                added_at: now_unix(),
            },
        )
        .map_err(|e| StoreError::Other(e.to_string()))?;
        self.set_needs_reauth(store, account_id, false);
        if existing.is_none() {
            self.stores.lock().unwrap().push(s.clone());
        }
        Ok(s)
    }

    /// Signs the account out and forgets it: its token, its row, and its ownership of games
    /// (games nobody else owns and that aren't installed leave the library).
    pub async fn remove(&self, store: StoreId, account_id: &str) -> Result<(), String> {
        let removed = {
            let mut stores = self.stores.lock().unwrap();
            let pos = stores.iter().position(|s| s.id() == store && s.account_id() == account_id);
            pos.map(|i| stores.remove(i))
        };
        if let Some(s) = removed {
            if let Err(e) = s.logout().await {
                tracing::warn!(store = store.as_str(), error = %e, "sign-out failed; forgetting the account anyway");
            }
        }
        self.secrets.delete(&refresh_key(store, account_id)).map_err(|e| e.to_string())?;
        {
            // The store is already out of `stores`, so a refresh applying this account's result
            // either finished before this point or will skip it (see `while_linked`).
            let _guard = self.sync_lock.lock().unwrap();
            let conn = self.db.lock().unwrap();
            accounts::remove(&conn, store.as_str(), account_id).map_err(|e| e.to_string())?;
            games::sync_account(&conn, store.as_str(), account_id, &[]).map_err(|e| e.to_string())?;
        }
        self.set_needs_reauth(store, account_id, false);
        Ok(())
    }

    /// Every linked account with its name and status, in link order. No network: an account whose
    /// sign-in was rejected (or whose token is gone) is "Sign in again", the rest are linked.
    pub fn list_info(&self) -> Vec<AccountInfo> {
        let rows = accounts::list(&self.db.lock().unwrap()).unwrap_or_default();
        let linked = self.stores();
        rows.into_iter()
            .filter_map(|row| {
                let store = StoreId::parse(&row.store)?;
                linked.iter().find(|s| s.id() == store && s.account_id() == row.account_id)?;
                let status = if self.needs_reauth(store, &row.account_id) {
                    AccountStatus::NeedsReauth
                } else {
                    AccountStatus::Linked { display_name: row.display_name.clone() }
                };
                Some(AccountInfo { store, account_id: row.account_id, display_name: row.display_name, status })
            })
            .collect()
    }

    /// Exchanges an Epic sign-in code and links (or revives) the account it belongs to.
    ///
    /// `replacing` is the account the user chose "Sign in again" on. When it is the placeholder
    /// `migrated` account (a legacy sign-in that never learned its real id) and the sign-in turns
    /// out to be a different, not yet linked account, that row takes the real id instead of a
    /// second row being added.
    pub async fn epic_login(&self, code: &str, replacing: Option<&str>) -> Result<SignIn, StoreError> {
        let signin = EpicStore::with_endpoints(self.secrets.clone(), self.http.clone(), String::new(), self.epic_endpoints.clone());
        let name = signin.login_with_code(code).await?;
        let id = signin.account_id();
        if id.is_empty() {
            let _ = self.secrets.delete(&refresh_key(StoreId::Epic, ""));
            return Err(StoreError::Other("Epic didn't say which account signed in".into()));
        }
        let was_linked = self.store(StoreId::Epic, &id).is_some();
        match replacing {
            Some(old) if old == MIGRATED_ID && id != old && !was_linked && self.store(StoreId::Epic, old).is_some() => {
                self.adopt_real_id(old, &id, &name)?;
            }
            _ => {
                self.add(StoreId::Epic, &id, &name)?;
            }
        }
        Ok(SignIn { account_id: id, display_name: name, was_linked })
    }

    /// Exchanges a GOG sign-in code and links (or revives) the account it belongs to.
    pub async fn gog_login(&self, code: &str) -> Result<SignIn, StoreError> {
        let signin = GogStore::with_endpoints(self.secrets.clone(), self.http.clone(), String::new(), self.gog_endpoints.clone());
        let (id, name) = signin.login_with_code(code).await?;
        let was_linked = self.store(StoreId::Gog, &id).is_some();
        self.add(StoreId::Gog, &id, &name)?;
        Ok(SignIn { account_id: id, display_name: name, was_linked })
    }

    /// Saves a finished sign-in and links (or revives) its account.
    fn link(&self, store: StoreId, id: String, name: String, secret: &str) -> Result<SignIn, StoreError> {
        let was_linked = self.store(store, &id).is_some();
        self.secrets.set(&refresh_key(store, &id), secret).map_err(|e| StoreError::Other(e.to_string()))?;
        self.add(store, &id, &name)?;
        Ok(SignIn { account_id: id, display_name: name, was_linked })
    }

    pub fn steam_login(&self, s: SignedIn) -> Result<SignIn, StoreError> {
        self.link(StoreId::Steam, s.steam_id, s.name, &s.saved.to_secret())
    }

    /// Links the itch.io account an API key belongs to.
    pub async fn itch_login(&self, key: &str) -> Result<SignIn, StoreError> {
        let (id, name) = itch::whose_key(&self.http, None, key.trim()).await?;
        self.link(StoreId::Itch, id, name, key.trim())
    }

    pub async fn amazon_login(&self, attempt: &amazon::Attempt, code: &str) -> Result<SignIn, StoreError> {
        let s = amazon::sign_in(&self.http, &Default::default(), attempt, code).await?;
        self.link(StoreId::Amazon, s.account_id, s.name, &s.secret)
    }

    /// Gives the linked Epic account `old` the id `new` (its games, installs and queue follow),
    /// keeping its place in the link order. The fresh token is already stored under `new`.
    fn adopt_real_id(&self, old: &str, new: &str, name: &str) -> Result<(), StoreError> {
        let other = |e: &dyn std::fmt::Display| StoreError::Other(e.to_string());
        {
            let conn = self.db.lock().unwrap();
            accounts::rename(&conn, "epic", old, new).map_err(|e| other(&e))?;
            accounts::upsert(
                &conn,
                &AccountRow { store: "epic".into(), account_id: new.into(), display_name: name.into(), added_at: now_unix() },
            )
            .map_err(|e| other(&e))?;
        }
        let _ = self.secrets.delete(&refresh_key(StoreId::Epic, old));
        let fresh = self.build(StoreId::Epic, new).ok_or_else(|| StoreError::Other("couldn't set up the Epic account".into()))?;
        {
            let mut stores = self.stores.lock().unwrap();
            match stores.iter().position(|s| s.id() == StoreId::Epic && s.account_id() == old) {
                Some(i) => stores[i] = fresh,
                None => stores.push(fresh),
            }
        }
        self.set_needs_reauth(StoreId::Epic, old, false);
        self.set_needs_reauth(StoreId::Epic, new, false);
        Ok(())
    }
}

/// The id the legacy Epic account gets until a token refresh tells us its real one.
const MIGRATED_ID: &str = "migrated";

/// What an Epic sign-in produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignIn {
    pub account_id: String,
    pub display_name: String,
    /// The account was already linked (the sign-in just refreshed it).
    pub was_linked: bool,
}

/// One linked account as the Accounts page shows it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AccountInfo {
    pub store: StoreId,
    pub account_id: String,
    pub display_name: String,
    pub status: AccountStatus,
}

const LEGACY_REFRESH: &str = "epic/refresh_token";
const LEGACY_NAME: &str = "epic/display_name";
const LEGACY_ACCOUNT: &str = "epic/account_id";

/// Turns the single pre-accounts Epic sign-in into a normal linked account.
///
/// Does nothing (returns `Ok(None)`) unless a legacy refresh token exists and no Epic account is
/// recorded yet (if that account is the migrated one, leftover legacy keys are deleted). Otherwise the token moves to `epic/<id>/refresh_token`, the account row is created,
/// every Epic game gets `owners = [id]`, every Epic install gets `account_id = id`, the legacy keys
/// are deleted and the id is returned. Safe to re-run after an interruption: the legacy keys are
/// removed last.
pub fn migrate_legacy_epic(conn: &Connection, secrets: &dyn SecretStore) -> Result<Option<String>, String> {
    let Some(token) = secrets.get(LEGACY_REFRESH).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let id = secrets
        .get(LEGACY_ACCOUNT)
        .map_err(|e| e.to_string())?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "migrated".to_string());
    let epic_rows: Vec<AccountRow> =
        accounts::list(conn).map_err(|e| e.to_string())?.into_iter().filter(|a| a.store == "epic").collect();
    if !epic_rows.is_empty() {
        // An earlier run committed but was interrupted before deleting the legacy keys.
        let finished = epic_rows.iter().any(|a| a.account_id == id)
            && secrets.get(&format!("epic/{id}/refresh_token")).map_err(|e| e.to_string())?.is_some();
        if finished {
            for key in [LEGACY_REFRESH, LEGACY_NAME, LEGACY_ACCOUNT] {
                secrets.delete(key).map_err(|e| e.to_string())?;
            }
        }
        return Ok(None);
    }
    let name = secrets
        .get(LEGACY_NAME)
        .map_err(|e| e.to_string())?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Epic account".to_string());

    secrets.set(&format!("epic/{id}/refresh_token"), &token).map_err(|e| e.to_string())?;

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    accounts::upsert(&tx, &AccountRow { store: "epic".into(), account_id: id.clone(), display_name: name, added_at: now_unix() })
        .map_err(|e| e.to_string())?;
    let owners = serde_json::to_string(&[&id]).map_err(|e| e.to_string())?;
    tx.execute("UPDATE games SET owners = ?1 WHERE store = 'epic'", params![owners]).map_err(|e| e.to_string())?;
    tx.execute("UPDATE installs SET account_id = ?1 WHERE store = 'epic'", params![id]).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;

    for key in [LEGACY_REFRESH, LEGACY_NAME, LEGACY_ACCOUNT] {
        secrets.delete(key).map_err(|e| e.to_string())?;
    }
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{games, installs, open_in_memory};
    use crate::secrets::MemorySecrets;

    fn seed(conn: &Connection) {
        games::upsert_many(
            conn,
            &[games::GameRow {
                store: "epic".into(),
                store_game_id: "fortnite".into(),
                title: "Fortnite".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        installs::put(
            conn,
            &installs::InstallRow {
                store: "epic".into(),
                store_game_id: "fortnite".into(),
                path: r"C:\Games\Fortnite".into(),
                build: "1".into(),
                size: 1,
                account_id: None,
            },
        )
        .unwrap();
    }

    fn legacy_secrets(with_id: bool) -> MemorySecrets {
        let s = MemorySecrets::default();
        s.set("epic/refresh_token", "tok").unwrap();
        s.set("epic/display_name", "Ed").unwrap();
        if with_id {
            s.set("epic/account_id", "acc1").unwrap();
        }
        s
    }

    #[test]
    fn upgrading_with_one_epic_account_keeps_it_linked_with_its_games_and_installs() {
        let conn = open_in_memory().unwrap();
        seed(&conn);
        let secrets = legacy_secrets(true);

        assert_eq!(migrate_legacy_epic(&conn, &secrets).unwrap(), Some("acc1".to_string()));

        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("tok"));
        for k in ["epic/refresh_token", "epic/display_name", "epic/account_id"] {
            assert_eq!(secrets.get(k).unwrap(), None, "{k} should be gone");
        }
        let accs = accounts::list(&conn).unwrap();
        assert_eq!(accs.len(), 1);
        assert_eq!((accs[0].store.as_str(), accs[0].account_id.as_str(), accs[0].display_name.as_str()), ("epic", "acc1", "Ed"));
        assert_eq!(games::list_by_store(&conn, "epic").unwrap()[0].owners, vec!["acc1"]);
        let inst = installs::get(&conn, "epic", "fortnite").unwrap().unwrap();
        assert_eq!(inst.account_id.as_deref(), Some("acc1"));
        assert_eq!(inst.path, r"C:\Games\Fortnite");
    }

    #[test]
    fn running_the_migration_again_changes_nothing() {
        let conn = open_in_memory().unwrap();
        seed(&conn);
        let secrets = legacy_secrets(true);
        migrate_legacy_epic(&conn, &secrets).unwrap();
        let before = accounts::list(&conn).unwrap();
        assert_eq!(migrate_legacy_epic(&conn, &secrets).unwrap(), None);
        assert_eq!(accounts::list(&conn).unwrap(), before);
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("tok"));
    }

    #[test]
    fn without_a_legacy_token_nothing_happens() {
        let conn = open_in_memory().unwrap();
        assert_eq!(migrate_legacy_epic(&conn, &MemorySecrets::default()).unwrap(), None);
        assert!(accounts::list(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_missing_account_id_falls_back_to_migrated() {
        let conn = open_in_memory().unwrap();
        seed(&conn);
        let secrets = legacy_secrets(false);
        assert_eq!(migrate_legacy_epic(&conn, &secrets).unwrap(), Some("migrated".to_string()));
        assert_eq!(secrets.get("epic/migrated/refresh_token").unwrap().as_deref(), Some("tok"));
        assert_eq!(games::list_by_store(&conn, "epic").unwrap()[0].owners, vec!["migrated"]);
    }

    #[test]
    fn legacy_keys_left_by_an_interrupted_migration_are_cleaned_up() {
        let conn = open_in_memory().unwrap();
        seed(&conn);
        let secrets = legacy_secrets(true);
        // The migration committed (row + new secret) but stopped before deleting the legacy keys.
        secrets.set("epic/acc1/refresh_token", "tok").unwrap();
        accounts::upsert(&conn, &AccountRow { store: "epic".into(), account_id: "acc1".into(), display_name: "Ed".into(), added_at: 1 }).unwrap();
        assert_eq!(migrate_legacy_epic(&conn, &secrets).unwrap(), None);
        for k in ["epic/refresh_token", "epic/display_name", "epic/account_id"] {
            assert_eq!(secrets.get(k).unwrap(), None, "{k} should be gone");
        }
        assert_eq!(secrets.get("epic/acc1/refresh_token").unwrap().as_deref(), Some("tok"));
    }

    #[test]
    fn an_existing_epic_account_blocks_the_migration() {
        let conn = open_in_memory().unwrap();
        accounts::upsert(&conn, &AccountRow { store: "epic".into(), account_id: "x".into(), display_name: "X".into(), added_at: 1 }).unwrap();
        let secrets = legacy_secrets(true);
        assert_eq!(migrate_legacy_epic(&conn, &secrets).unwrap(), None);
        assert_eq!(secrets.get("epic/refresh_token").unwrap().as_deref(), Some("tok"));
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    use crate::db::{games, installs, open_in_memory, queue};
    use crate::downloads::disk::FreeSpace;
    use crate::downloads::{DownloadEvents, DownloadManager, JobKind, JobState, JobView, ManagerConfig};
    use crate::library::LibraryService;
    use crate::secrets::MemorySecrets;
    use crate::store::fake::FakeStore;
    use crate::store::{AccountStatus, GameKey, StoreError, StoreId};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct NoEvents;
    impl DownloadEvents for NoEvents {
        fn job_changed(&self, _: &JobView) {}
    }
    struct Roomy;
    impl FreeSpace for Roomy {
        fn available(&self, _: &std::path::Path) -> u64 {
            u64::MAX
        }
    }

    fn epic_fake(account: &str, ids: &[&str]) -> Arc<FakeStore> {
        Arc::new(
            FakeStore::new(StoreId::Epic)
                .with_account(account)
                .with_library(ids.iter().map(|id| FakeStore::game(StoreId::Epic, id, &id.to_uppercase())).collect()),
        )
    }

    fn key(id: &str) -> GameKey {
        GameKey { store: StoreId::Epic, id: id.into() }
    }

    fn owners(lib: &LibraryService, id: &str) -> Vec<String> {
        lib.cached().into_iter().find(|e| e.game.key.id == id).unwrap().owners
    }

    #[tokio::test]
    async fn two_accounts_owning_one_game_share_one_entry_and_the_other_takes_over_when_one_is_removed() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let a1 = epic_fake("a1", &["g"]);
        let a2 = epic_fake("a2", &["g"]);
        let reg = AccountRegistry::with_stores(db.clone(), vec![a1.clone(), a2.clone()]);
        let lib = LibraryService::new(reg.clone(), db.clone());
        lib.refresh().await;
        let entries = lib.cached();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].owners, vec!["a1", "a2"]);

        let tmp = tempfile::tempdir().unwrap();
        let mgr = DownloadManager::new(reg.resolver(), db.clone(), Arc::new(NoEvents), Arc::new(Roomy), ManagerConfig::default());
        let id = mgr.enqueue(key("g"), tmp.path().join("g"), JobKind::Install).await.unwrap();
        let row = queue::list_ordered(&db.lock().unwrap()).unwrap().into_iter().find(|r| r.id == id).unwrap();
        assert_eq!(row.account_id.as_deref(), Some("a1"));
        for _ in 0..500 {
            if mgr.snapshot().iter().any(|j| j.id == id && j.state == JobState::Done) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let inst = installs::get(&db.lock().unwrap(), "epic", "g").unwrap().unwrap();
        assert_eq!(inst.account_id.as_deref(), Some("a1"));
        assert_eq!(a1.install_calls.lock().unwrap().len(), 1);
        assert!(a2.install_calls.lock().unwrap().is_empty());

        reg.remove(StoreId::Epic, "a1").await.unwrap();
        lib.refresh().await;
        assert!(reg.store(StoreId::Epic, "a1").is_none());
        assert_eq!(reg.store_for(&key("g"), Some("a1")).unwrap().account_id(), "a2");
        assert_eq!(owners(&lib, "g"), vec!["a2"]);
    }

    #[tokio::test]
    async fn one_expired_account_does_not_stop_the_other_from_refreshing() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let a1 = epic_fake("a1", &["g"]);
        let a2 = epic_fake("a2", &[]);
        let reg = AccountRegistry::with_stores(db.clone(), vec![a1.clone(), a2.clone()]);
        let lib = LibraryService::new(reg.clone(), db.clone());
        lib.refresh().await;

        *a1.library_error.lock().unwrap() = Some(StoreError::AuthExpired);
        *a2.library.lock().unwrap() = vec![FakeStore::game(StoreId::Epic, "h", "H")];
        let results = lib.refresh().await;

        let r = |acc: &str| results.iter().find(|r| r.account_id == acc).unwrap().result.clone();
        assert_eq!(r("a1"), Err(StoreError::AuthExpired));
        assert_eq!(r("a2"), Ok(1));
        assert_eq!(owners(&lib, "h"), vec!["a2"]);
        assert_eq!(owners(&lib, "g"), vec!["a1"]);
        assert!(reg.needs_reauth(StoreId::Epic, "a1"));
        assert!(!reg.needs_reauth(StoreId::Epic, "a2"));
        // Its only owner is expired: it is still used, so the job says "Sign in again".
        assert_eq!(reg.store_for(&key("g"), None).unwrap().account_id(), "a1");
    }

    #[tokio::test]
    async fn an_expired_preferred_account_falls_back_to_another_owner() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let a1 = epic_fake("a1", &["g"]);
        let a2 = epic_fake("a2", &["g"]);
        let reg = AccountRegistry::with_stores(db.clone(), vec![a1.clone(), a2.clone()]);
        let lib = LibraryService::new(reg.clone(), db.clone());
        lib.refresh().await;
        assert_eq!(reg.store_for(&key("g"), Some("a2")).unwrap().account_id(), "a2");
        assert_eq!(reg.store_for(&key("g"), None).unwrap().account_id(), "a1");
        reg.set_needs_reauth(StoreId::Epic, "a1", true);
        assert_eq!(reg.store_for(&key("g"), Some("a1")).unwrap().account_id(), "a2");
        // A game nobody linked owns has no store.
        assert!(reg.store_for(&key("nope"), None).is_none());
    }

    #[tokio::test]
    async fn an_account_removed_during_a_refresh_does_not_come_back_as_an_owner() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let mut slow = FakeStore::new(StoreId::Epic)
            .with_account("a1")
            .with_library(vec![FakeStore::game(StoreId::Epic, "g", "G")]);
        slow.fetch_delay = Duration::from_millis(300);
        let a1 = Arc::new(slow);
        let a2 = epic_fake("a2", &["h"]);
        let reg = AccountRegistry::with_stores(db.clone(), vec![a1.clone(), a2.clone()]);
        let lib = LibraryService::new(reg.clone(), db.clone());

        let (results, removed) = tokio::join!(lib.refresh(), async {
            tokio::time::sleep(Duration::from_millis(50)).await; // a1's fetch is in flight
            reg.remove(StoreId::Epic, "a1").await
        });
        removed.unwrap();

        let a1_result = results.iter().find(|r| r.account_id == "a1").unwrap();
        assert!(a1_result.result.is_err(), "a removed account's late result is not applied");
        let rows = games::list_by_store(&db.lock().unwrap(), "epic").unwrap();
        assert!(rows.iter().all(|g| !g.owners.contains(&"a1".to_string())), "{rows:?}");
        assert!(!rows.iter().any(|g| g.store_game_id == "g"), "g had no other owner and isn't installed");
        assert!(!reg.needs_reauth(StoreId::Epic, "a1"));
        assert_eq!(owners(&lib, "h"), vec!["a2"]);
    }

    #[tokio::test]
    async fn a_shared_game_uses_the_first_linked_owner_whatever_order_they_synced_in() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let a1 = epic_fake("a1", &["g"]);
        let a2 = epic_fake("a2", &["g"]);
        let reg = AccountRegistry::with_stores(db.clone(), vec![a1.clone(), a2.clone()]);
        let lib = LibraryService::new(reg.clone(), db.clone());
        // a1 (linked first) fails its first refresh, so a2 syncs first.
        *a1.library_error.lock().unwrap() = Some(StoreError::Network("down".into()));
        lib.refresh().await;
        lib.refresh().await;
        assert_eq!(owners(&lib, "g"), vec!["a2", "a1"]);
        assert_eq!(reg.store_for(&key("g"), None).unwrap().account_id(), "a1");
        // Preferences are unchanged otherwise.
        assert_eq!(reg.store_for(&key("g"), Some("a2")).unwrap().account_id(), "a2");
        reg.set_needs_reauth(StoreId::Epic, "a1", true);
        assert_eq!(reg.store_for(&key("g"), None).unwrap().account_id(), "a2");
    }

    #[tokio::test]
    async fn without_an_owner_the_download_says_to_sign_in() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let reg = AccountRegistry::with_stores(db.clone(), vec![]);
        let mgr = DownloadManager::new(reg.resolver(), db.clone(), Arc::new(NoEvents), Arc::new(Roomy), ManagerConfig::default());
        let tmp = tempfile::tempdir().unwrap();
        let err = mgr.enqueue(key("g"), tmp.path().join("g"), JobKind::Install).await.unwrap_err();
        assert_eq!(err.to_string(), "No linked account owns this game — sign in to one that does");
    }

    #[tokio::test]
    async fn adding_an_account_twice_keeps_one_store_and_refreshes_its_name() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let reg = Arc::new(AccountRegistry::new(
            db.clone(),
            Arc::new(MemorySecrets::default()),
            reqwest::Client::new(),
            Arc::new(crate::downloads::RateLimiter::new(None)),
        ));
        let first = reg.add(StoreId::Epic, "acc1", "Ed").unwrap();
        let second = reg.add(StoreId::Epic, "acc1", "Edward").unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(reg.stores().len(), 1);
        let rows = accounts::list(&db.lock().unwrap()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].display_name, "Edward");
    }

    #[tokio::test]
    async fn a_migrated_epic_account_takes_its_real_id_on_first_refresh() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "eg1~access", "expires_in": 7200,
                "refresh_token": "eg1~refresh-2", "account_id": "acc9", "displayName": "Ed"
            })))
            .mount(&server)
            .await;

        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let secrets = Arc::new(MemorySecrets::default());
        {
            let conn = db.lock().unwrap();
            seed(&conn);
            secrets.set("epic/refresh_token", "tok").unwrap();
            secrets.set("epic/display_name", "Ed").unwrap();
            assert_eq!(migrate_legacy_epic(&conn, &*secrets).unwrap(), Some("migrated".to_string()));
        }
        let reg = Arc::new(
            AccountRegistry::new(db.clone(), secrets.clone(), reqwest::Client::new(), Arc::new(crate::downloads::RateLimiter::new(None)))
                .with_epic_endpoints(crate::epic::EpicEndpoints::all(&server.uri())),
        );
        reg.load();
        let s = reg.store(StoreId::Epic, "migrated").expect("migrated account loaded");
        assert_eq!(s.status().await, AccountStatus::Linked { display_name: "Ed".into() });

        assert_eq!(s.account_id(), "acc9");
        let rows = accounts::list(&db.lock().unwrap()).unwrap();
        assert_eq!(rows.iter().map(|a| a.account_id.as_str()).collect::<Vec<_>>(), vec!["acc9"]);
        assert_eq!(secrets.get("epic/acc9/refresh_token").unwrap().as_deref(), Some("eg1~refresh-2"));
        assert_eq!(secrets.get("epic/migrated/refresh_token").unwrap(), None);
        assert_eq!(games::list_by_store(&db.lock().unwrap(), "epic").unwrap()[0].owners, vec!["acc9"]);
        assert_eq!(installs::get(&db.lock().unwrap(), "epic", "fortnite").unwrap().unwrap().account_id.as_deref(), Some("acc9"));
        assert!(reg.store(StoreId::Epic, "acc9").is_some());
        assert!(reg.store(StoreId::Epic, "migrated").is_none());
    }

    async fn epic_token_server(account_id: &str) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/account/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "eg1~access", "expires_in": 7200,
                "refresh_token": "eg1~refresh-new", "account_id": account_id, "displayName": "Ed Real"
            })))
            .mount(&server)
            .await;
        server
    }

    fn registry_with_migrated(db: &Arc<Mutex<Connection>>, secrets: &Arc<MemorySecrets>, uri: &str) -> Arc<AccountRegistry> {
        {
            let conn = db.lock().unwrap();
            seed(&conn);
            secrets.set("epic/refresh_token", "stale").unwrap();
            secrets.set("epic/display_name", "Ed").unwrap();
            assert_eq!(migrate_legacy_epic(&conn, &**secrets).unwrap(), Some("migrated".to_string()));
        }
        let reg = Arc::new(
            AccountRegistry::new(db.clone(), secrets.clone(), reqwest::Client::new(), Arc::new(crate::downloads::RateLimiter::new(None)))
                .with_epic_endpoints(crate::epic::EpicEndpoints::all(uri)),
        );
        reg.load();
        reg
    }

    #[tokio::test]
    async fn signing_in_again_on_a_migrated_account_renames_it_instead_of_adding_a_second_row() {
        let server = epic_token_server("acc9").await;
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let secrets = Arc::new(MemorySecrets::default());
        let reg = registry_with_migrated(&db, &secrets, &server.uri());
        reg.set_needs_reauth(StoreId::Epic, "migrated", true);

        let login = reg.epic_login("code", Some("migrated")).await.unwrap();

        assert_eq!((login.account_id.as_str(), login.display_name.as_str(), login.was_linked), ("acc9", "Ed Real", false));
        let rows = accounts::list(&db.lock().unwrap()).unwrap();
        assert_eq!(rows.iter().map(|a| (a.account_id.as_str(), a.display_name.as_str())).collect::<Vec<_>>(), vec![("acc9", "Ed Real")]);
        assert_eq!(games::list_by_store(&db.lock().unwrap(), "epic").unwrap()[0].owners, vec!["acc9"]);
        assert_eq!(installs::get(&db.lock().unwrap(), "epic", "fortnite").unwrap().unwrap().account_id.as_deref(), Some("acc9"));
        assert_eq!(secrets.get("epic/acc9/refresh_token").unwrap().as_deref(), Some("eg1~refresh-new"));
        assert_eq!(secrets.get("epic/migrated/refresh_token").unwrap(), None);
        assert!(reg.store(StoreId::Epic, "migrated").is_none());
        assert_eq!(reg.stores().len(), 1);
        assert!(reg.store(StoreId::Epic, "acc9").is_some());
        assert!(!reg.needs_reauth(StoreId::Epic, "migrated") && !reg.needs_reauth(StoreId::Epic, "acc9"));
    }

    #[tokio::test]
    async fn signing_in_to_an_already_linked_account_reports_it_and_leaves_migrated_alone() {
        let server = epic_token_server("acc9").await;
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let secrets = Arc::new(MemorySecrets::default());
        let reg = registry_with_migrated(&db, &secrets, &server.uri());
        reg.add(StoreId::Epic, "acc9", "Ed").unwrap();

        let login = reg.epic_login("code", Some("migrated")).await.unwrap();

        assert!(login.was_linked);
        assert_eq!(reg.stores().len(), 2);
        assert!(reg.store(StoreId::Epic, "migrated").is_some());
    }

    #[tokio::test]
    async fn without_a_target_a_new_epic_account_is_added_beside_migrated() {
        let server = epic_token_server("acc9").await;
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let secrets = Arc::new(MemorySecrets::default());
        let reg = registry_with_migrated(&db, &secrets, &server.uri());
        let login = reg.epic_login("code", None).await.unwrap();
        assert!(!login.was_linked);
        let ids: Vec<_> = reg.stores().iter().map(|s| s.account_id()).collect();
        assert_eq!(ids, vec!["migrated", "acc9"]);
    }

    #[tokio::test]
    async fn a_gog_sign_in_links_an_account_and_a_second_one_is_recognised() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a", "expires_in": 3600, "refresh_token": "r", "user_id": "777"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/userData.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"username": "gogger"})))
            .mount(&server)
            .await;
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let secrets = Arc::new(MemorySecrets::default());
        let reg = AccountRegistry::new(db.clone(), secrets.clone(), reqwest::Client::new(), Arc::new(crate::downloads::RateLimiter::new(None)))
            .with_gog_endpoints(GogEndpoints::all(&server.uri()));
        let first = reg.gog_login("code").await.unwrap();
        assert_eq!((first.account_id.as_str(), first.display_name.as_str(), first.was_linked), ("777", "gogger", false));
        let again = reg.gog_login("code").await.unwrap();
        assert!(again.was_linked);
        assert_eq!(reg.stores().len(), 1);
        assert_eq!(secrets.get("gog/777/refresh_token").unwrap().as_deref(), Some("r"));
        assert_eq!(
            reg.list_info(),
            vec![AccountInfo { store: StoreId::Gog, account_id: "777".into(), display_name: "gogger".into(), status: AccountStatus::Linked { display_name: "gogger".into() } }]
        );
        // A restart rebuilds the GOG store from the accounts table.
        reg.load();
        assert_eq!(reg.store(StoreId::Gog, "777").unwrap().status().await, AccountStatus::Linked { display_name: "gogger".into() });
    }

    #[tokio::test]
    async fn the_accounts_list_shows_name_and_status_for_each_account() {
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let reg = Arc::new(AccountRegistry::new(
            db.clone(),
            Arc::new(MemorySecrets::default()),
            reqwest::Client::new(),
            Arc::new(crate::downloads::RateLimiter::new(None)),
        ));
        reg.add(StoreId::Epic, "a1", "One").unwrap();
        reg.add(StoreId::Epic, "a2", "Two").unwrap();
        reg.set_needs_reauth(StoreId::Epic, "a2", true);
        let list = reg.list_info();
        assert_eq!(
            list,
            vec![
                AccountInfo { store: StoreId::Epic, account_id: "a1".into(), display_name: "One".into(), status: AccountStatus::Linked { display_name: "One".into() } },
                AccountInfo { store: StoreId::Epic, account_id: "a2".into(), display_name: "Two".into(), status: AccountStatus::NeedsReauth },
            ]
        );
    }

    fn seed(conn: &Connection) {
        games::upsert_many(
            conn,
            &[games::GameRow {
                store: "epic".into(),
                store_game_id: "fortnite".into(),
                title: "Fortnite".into(),
                art_url: None,
                install_size: None,
                third_party: None,
                extra_json: None,
                owners: Vec::new(),
            }],
        )
        .unwrap();
        installs::put(
            conn,
            &installs::InstallRow {
                store: "epic".into(),
                store_game_id: "fortnite".into(),
                path: r"C:\Games\Fortnite".into(),
                build: "1".into(),
                size: 1,
                account_id: None,
            },
        )
        .unwrap();
    }
}
