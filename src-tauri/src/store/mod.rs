//! The interface every store backend (Epic, GOG, Steam) implements.

#[cfg(any(test, feature = "fake-store"))]
pub mod fake;
pub mod text;

use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreId {
    Epic,
    Gog,
    Steam,
    Itch,
    Amazon,
    /// Added by the user from their own PC; has no accounts.
    Local,
}

impl StoreId {
    pub const ALL: [StoreId; 6] = [StoreId::Epic, StoreId::Gog, StoreId::Steam, StoreId::Itch, StoreId::Amazon, StoreId::Local];

    pub fn as_str(self) -> &'static str {
        match self {
            StoreId::Epic => "epic",
            StoreId::Gog => "gog",
            StoreId::Steam => "steam",
            StoreId::Itch => "itch",
            StoreId::Amazon => "amazon",
            StoreId::Local => "local",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            StoreId::Epic => "Epic",
            StoreId::Gog => "GOG",
            StoreId::Steam => "Steam",
            StoreId::Itch => "itch.io",
            StoreId::Amazon => "Amazon Games",
            StoreId::Local => "On this PC",
        }
    }

    pub fn parse(s: &str) -> Option<StoreId> {
        StoreId::ALL.into_iter().find(|id| id.as_str() == s)
    }
}

/// Identifies one game in one store. String form: "epic:<id>".
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GameKey {
    pub store: StoreId,
    pub id: String,
}

impl std::fmt::Display for GameKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.store.as_str(), self.id)
    }
}

impl std::str::FromStr for GameKey {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (store, id) = s.split_once(':').ok_or_else(|| format!("bad game key: {s}"))?;
        let store = StoreId::parse(store).ok_or_else(|| format!("unknown store: {store}"))?;
        if id.is_empty() {
            return Err(format!("bad game key: {s}"));
        }
        Ok(GameKey { store, id: id.to_string() })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnedGame {
    pub key: GameKey,
    pub title: String,
    pub art_url: Option<String>,
    pub install_size: Option<u64>,
    pub third_party_launcher: Option<String>,
    pub prerequisites: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind")]
pub enum AccountStatus {
    NotLinked,
    Linked { display_name: String },
    NeedsReauth,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub bytes_done: u64,
    pub bytes_total: u64,
}

pub type ProgressSink = tokio::sync::watch::Sender<Progress>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledBuild {
    pub build: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub ok: bool,
    pub bad_files: Vec<String>,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize)]
pub enum StoreError {
    #[error("not linked")]
    NotLinked,
    #[error("sign in again")]
    AuthExpired,
    #[error("network: {0}")]
    Network(String),
    #[error("not enough disk space")]
    DiskFull,
    #[error("corrupt: {0}")]
    Corrupt(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

/// How to start a game: which exe, with what arguments, in which folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub exe: std::path::PathBuf,
    pub args: Vec<String>,
    pub cwd: std::path::PathBuf,
}

/// Shown when no linked account can download or start a game.
pub const NO_OWNER: &str = "No linked account owns this game — sign in to one that does";

/// Picks the store (account) to use for a game: `(game, preferred account)` → store.
/// Built from `AccountRegistry::store_for`; tests pass a closure.
pub type StoreResolver = std::sync::Arc<dyn Fn(&GameKey, Option<&str>) -> Option<std::sync::Arc<dyn Store>> + Send + Sync>;

#[async_trait::async_trait]
pub trait Store: Send + Sync {
    /// The command that starts an installed game in `dir`.
    async fn launch_spec(&self, game: &GameKey, dir: &Path) -> Result<LaunchSpec, StoreError>;
    /// The program that command runs.
    async fn program(&self, game: &GameKey, dir: &Path) -> Result<std::path::PathBuf, StoreError> {
        Ok(self.launch_spec(game, dir).await?.exe)
    }
    fn id(&self) -> StoreId;
    /// The linked account this store instance acts as (the store's own account id).
    fn account_id(&self) -> String;
    async fn status(&self) -> AccountStatus;
    async fn logout(&self) -> Result<(), StoreError>;
    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError>;
    /// Resumable and idempotent: re-running on a partial dir finishes it.
    async fn install(
        &self,
        game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<InstalledBuild, StoreError>;
    async fn verify(
        &self,
        game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<VerifyReport, StoreError>;
    async fn latest_build(&self, game: &GameKey) -> Result<String, StoreError>;
    /// Whether the game needs the Steam app to start (Steam only). Checked without downloading it.
    async fn needs_steam(&self, _game: &GameKey) -> Result<Option<crate::steam::drm::Need>, StoreError> {
        Ok(None)
    }
    /// The store's description of a game as plain text, if it has one.
    async fn description(&self, _game: &GameKey) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_key_displays_as_store_colon_id() {
        let k = GameKey { store: StoreId::Epic, id: "abc".into() };
        assert_eq!(k.to_string(), "epic:abc");
    }

    #[test]
    fn game_key_parses_back() {
        let k: GameKey = "epic:abc".parse().unwrap();
        assert_eq!(k, GameKey { store: StoreId::Epic, id: "abc".into() });
    }

    #[test]
    fn game_key_keeps_colons_in_the_id() {
        let k: GameKey = "steam:a:b".parse().unwrap();
        assert_eq!(k.id, "a:b");
    }

    #[test]
    fn game_key_rejects_unknown_store_or_missing_id() {
        assert!("origin:abc".parse::<GameKey>().is_err());
        assert!("epic:".parse::<GameKey>().is_err());
        assert!("epic".parse::<GameKey>().is_err());
    }
}
