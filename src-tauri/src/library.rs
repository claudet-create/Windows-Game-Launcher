//! Merges every store's library into one cached, sorted list.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::accounts::AccountRegistry;
use crate::db::{games, installs, Connection};
use crate::steam::drm::Need;
use crate::store::{GameKey, OwnedGame, StoreError, StoreId};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InstallInfo {
    pub path: String,
    pub build: String,
    pub size: u64,
    /// The account that installed it (None for installs from before accounts existed).
    pub account_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LibraryEntry {
    pub game: OwnedGame,
    pub installed: Option<InstallInfo>,
    /// Linked accounts that own the game. Empty for an installed game no account owns any more.
    pub owners: Vec<String>,
    /// Steam games: whether they need the Steam app to start.
    pub needs_steam: Option<Need>,
    /// Steam games: they come with setup steps WGL doesn't run.
    pub setup_script: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoreLibraryResult {
    pub store: StoreId,
    pub account_id: String,
    pub result: Result<usize, StoreError>,
}

pub struct LibraryService {
    registry: Arc<AccountRegistry>,
    db: Arc<Mutex<Connection>>,
}

fn to_row(g: &OwnedGame) -> games::GameRow {
    games::GameRow {
        store: g.key.store.as_str().to_string(),
        store_game_id: g.key.id.clone(),
        title: g.title.clone(),
        art_url: g.art_url.clone(),
        install_size: g.install_size.map(|s| s as i64),
        third_party: g.third_party_launcher.clone(),
        extra_json: None,
        owners: Vec::new(),
    }
}

fn prerequisites(extra_json: Option<&str>) -> Vec<String> {
    extra_json
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|v| v.get("prerequisites").cloned())
        .and_then(|p| serde_json::from_value::<Vec<String>>(p).ok())
        .unwrap_or_default()
}

fn from_row(store: StoreId, r: games::GameRow) -> OwnedGame {
    OwnedGame {
        prerequisites: prerequisites(r.extra_json.as_deref()),
        key: GameKey { store, id: r.store_game_id },
        title: r.title,
        art_url: r.art_url,
        install_size: r.install_size.map(|s| s as u64),
        third_party_launcher: r.third_party,
    }
}

impl LibraryService {
    pub fn new(registry: Arc<AccountRegistry>, db: Arc<Mutex<Connection>>) -> Self {
        LibraryService { registry, db }
    }

    /// Fetches every linked account at once. An account's ownership is updated only when its
    /// fetch succeeds; a rejected sign-in marks only that account "Sign in again".
    pub async fn refresh(&self) -> Vec<StoreLibraryResult> {
        let stores = self.registry.stores();
        let fetches = stores.iter().map(|s| async move {
            let res = s.fetch_library().await;
            // Read after the fetch: its token refresh may have given the account its real id.
            (s.id(), s.account_id(), res)
        });
        let results = futures::future::join_all(fetches).await;
        results
            .into_iter()
            .map(|(store, account_id, res)| {
                // Applied only if the account is still linked: one removed mid-fetch must not
                // come back as an owner (or as "Sign in again").
                let applied = self.registry.while_linked(store, &account_id, || {
                    let result = res.and_then(|list| {
                        let rows: Vec<_> = list.iter().map(to_row).collect();
                        games::sync_account(&self.db.lock().unwrap(), store.as_str(), &account_id, &rows)
                            .map_err(|e| StoreError::Other(e.to_string()))?;
                        Ok(list.len())
                    });
                    match &result {
                        Ok(_) => self.registry.set_needs_reauth(store, &account_id, false),
                        Err(StoreError::AuthExpired) => self.registry.set_needs_reauth(store, &account_id, true),
                        Err(_) => {}
                    }
                    result
                });
                let result = applied.unwrap_or(Err(StoreError::NotLinked));
                if let Err(e) = &result {
                    tracing::warn!(store = store.as_str(), error = %e, "library refresh failed");
                }
                StoreLibraryResult { store, account_id, result }
            })
            .collect()
    }

    pub fn cached(&self) -> Vec<LibraryEntry> {
        let conn = self.db.lock().unwrap();
        let installed: HashMap<(String, String), InstallInfo> = installs::list(&conn)
            .unwrap_or_default()
            .into_iter()
            .map(|i| {
                let info = InstallInfo { path: i.path, build: i.build, size: i.size as u64, account_id: i.account_id };
                ((i.store, i.store_game_id), info)
            })
            .collect();
        let mut entries: Vec<LibraryEntry> = StoreId::ALL
            .into_iter()
            .flat_map(|store| {
                games::list_by_store(&conn, store.as_str()).unwrap_or_default().into_iter().map(move |mut r| {
                    let owners = std::mem::take(&mut r.owners);
                    let extra: serde_json::Value = r.extra_json.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                    (from_row(store, r), owners, extra)
                })
            })
            .map(|(game, owners, extra)| {
                let installed = installed.get(&(game.key.store.as_str().to_string(), game.key.id.clone())).cloned();
                let needs_steam = serde_json::from_value(extra["needs_steam"].clone()).ok().flatten();
                LibraryEntry { game, installed, owners, needs_steam, setup_script: extra["setup_script"] == true }
            })
            .collect();
        entries.sort_by_key(|e| e.game.title.to_lowercase());
        entries
    }

    pub fn find(&self, key: &GameKey) -> Option<LibraryEntry> {
        self.cached().into_iter().find(|e| &e.game.key == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, installs, open_in_memory};
    use crate::store::fake::FakeStore;
    use crate::store::{StoreError, StoreId};
    use std::sync::{Arc, Mutex};

    fn setup() -> (Arc<FakeStore>, Arc<FakeStore>, LibraryService, Arc<Mutex<db::Connection>>) {
        let epic = Arc::new(FakeStore::new(StoreId::Epic).with_library(vec![
            FakeStore::game(StoreId::Epic, "h", "hades"),
            FakeStore::game(StoreId::Epic, "a", "Alan Wake"),
        ]));
        let gog = Arc::new(FakeStore::new(StoreId::Gog).with_library(vec![FakeStore::game(StoreId::Gog, "w", "Witcher 3")]));
        let conn = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let reg = crate::accounts::AccountRegistry::with_stores(conn.clone(), vec![epic.clone(), gog.clone()]);
        let svc = LibraryService::new(reg, conn.clone());
        (epic, gog, svc, conn)
    }

    #[tokio::test]
    async fn refresh_reports_each_store_separately() {
        let (_epic, gog, svc, _) = setup();
        *gog.library_error.lock().unwrap() = Some(StoreError::Network("x".into()));
        let results = svc.refresh().await;
        let epic_r = results.iter().find(|r| r.store == StoreId::Epic).unwrap();
        let gog_r = results.iter().find(|r| r.store == StoreId::Gog).unwrap();
        assert_eq!(epic_r.result, Ok(2));
        assert_eq!(gog_r.result, Err(StoreError::Network("x".into())));
    }

    #[tokio::test]
    async fn a_failing_store_keeps_its_previously_cached_games() {
        let (_epic, gog, svc, _) = setup();
        svc.refresh().await;
        *gog.library_error.lock().unwrap() = Some(StoreError::Network("down".into()));
        gog.library.lock().unwrap().clear();
        svc.refresh().await;
        let titles: Vec<_> = svc.cached().into_iter().map(|e| e.game.title).collect();
        assert!(titles.contains(&"Witcher 3".to_string()));
        assert_eq!(titles.len(), 3);
    }

    #[tokio::test]
    async fn cached_is_sorted_by_title_case_insensitively() {
        let (_e, _g, svc, _) = setup();
        svc.refresh().await;
        let titles: Vec<_> = svc.cached().into_iter().map(|e| e.game.title).collect();
        assert_eq!(titles, vec!["Alan Wake", "hades", "Witcher 3"]);
    }

    #[tokio::test]
    async fn installed_games_carry_install_info() {
        let (_e, _g, svc, conn) = setup();
        svc.refresh().await;
        installs::put(
            &conn.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: "h".into(), path: r"C:\G\Hades".into(), build: "2".into(), size: 99, account_id: None },
        )
        .unwrap();
        let entries = svc.cached();
        let hades = entries.iter().find(|e| e.game.key.id == "h").unwrap();
        assert_eq!(hades.installed, Some(InstallInfo { path: r"C:\G\Hades".into(), build: "2".into(), size: 99, account_id: None }));
        assert!(entries.iter().find(|e| e.game.key.id == "a").unwrap().installed.is_none());
    }

    #[tokio::test]
    async fn games_no_longer_owned_disappear_after_a_successful_refresh() {
        let (epic, _g, svc, _) = setup();
        svc.refresh().await;
        epic.library.lock().unwrap().retain(|g| g.key.id != "a");
        svc.refresh().await;
        assert!(!svc.cached().iter().any(|e| e.game.key.id == "a"));
    }

    #[tokio::test]
    async fn an_installed_game_nobody_owns_any_more_stays_without_owners() {
        let (epic, _g, svc, conn) = setup();
        svc.refresh().await;
        assert_eq!(svc.find(&GameKey { store: StoreId::Epic, id: "h".into() }).unwrap().owners, vec!["fake"]);
        installs::put(
            &conn.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: "h".into(), path: "p".into(), build: "1".into(), size: 1, account_id: Some("fake".into()) },
        )
        .unwrap();
        epic.library.lock().unwrap().clear();
        svc.refresh().await;
        let entries = svc.cached();
        assert!(!entries.iter().any(|e| e.game.key.id == "a"), "unowned, not installed: gone");
        let hades = entries.iter().find(|e| e.game.key.id == "h").expect("installed game stays");
        assert!(hades.owners.is_empty());
        assert!(hades.installed.is_some());
    }

    #[tokio::test]
    async fn prerequisites_come_from_extra_json() {
        let (_e, _g, svc, conn) = setup();
        svc.refresh().await;
        db::games::set_extra_json(&conn.lock().unwrap(), "epic", "h", r#"{"prerequisites":["VC++ 2019"]}"#).unwrap();
        let hades = svc.cached().into_iter().find(|e| e.game.key.id == "h").unwrap();
        assert_eq!(hades.game.prerequisites, vec!["VC++ 2019"]);
    }
}
