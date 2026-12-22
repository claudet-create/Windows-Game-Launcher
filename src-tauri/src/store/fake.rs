//! A configurable in-memory store used by tests (and the "fake-store" feature).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::*;

pub struct FakeStore {
    pub store_id: StoreId,
    /// The account this fake acts as ("fake" unless set with `with_account`).
    pub account: String,
    pub library: Mutex<Vec<OwnedGame>>,
    /// Returned (once) by the next `fetch_library` call.
    pub library_error: Mutex<Option<StoreError>>,
    pub status: Mutex<AccountStatus>,
    pub files: usize,
    pub file_size: u64,
    pub build: String,
    /// When set, the next install stops with this error once `bytes_done` reaches the threshold.
    pub fail_after_bytes: Mutex<Option<(u64, StoreError)>>,
    /// Pause between files, so tests can catch a job mid-flight.
    pub step_delay: Duration,
    /// Every dir `install` was called with, in order.
    pub install_calls: Mutex<Vec<PathBuf>>,
    /// Returned (once) by the next `verify` call.
    pub verify_error: Mutex<Option<StoreError>>,
    /// A delay at the start of install that ignores cancel (like a manifest download in flight).
    pub stubborn_delay: Duration,
    /// How many installs are running right now, and the most seen at once.
    pub running_installs: std::sync::atomic::AtomicUsize,
    pub max_running_installs: std::sync::atomic::AtomicUsize,
    /// What `launch_spec` returns.
    pub launch: Mutex<Option<LaunchSpec>>,
    /// How long `launch_spec` takes (like a sign-in round trip).
    pub launch_delay: Duration,
    /// How long `fetch_library` takes (so tests can act mid-fetch).
    pub fetch_delay: Duration,
}

impl FakeStore {
    pub fn new(store_id: StoreId) -> Self {
        FakeStore {
            store_id,
            account: "fake".into(),
            library: Mutex::new(Vec::new()),
            library_error: Mutex::new(None),
            status: Mutex::new(AccountStatus::Linked { display_name: "tester".into() }),
            files: 4,
            file_size: 250,
            build: "1.0".into(),
            fail_after_bytes: Mutex::new(None),
            step_delay: Duration::ZERO,
            install_calls: Mutex::new(Vec::new()),
            verify_error: Mutex::new(None),
            stubborn_delay: Duration::ZERO,
            running_installs: Default::default(),
            max_running_installs: Default::default(),
            launch: Mutex::new(None),
            launch_delay: Duration::ZERO,
            fetch_delay: Duration::ZERO,
        }
    }

    pub fn game(store: StoreId, id: &str, title: &str) -> OwnedGame {
        OwnedGame {
            key: GameKey { store, id: id.into() },
            title: title.into(),
            art_url: None,
            install_size: None,
            third_party_launcher: None,
            prerequisites: vec![],
        }
    }

    pub fn with_account(mut self, account: &str) -> Self {
        self.account = account.into();
        self
    }

    pub fn with_library(self, games: Vec<OwnedGame>) -> Self {
        *self.library.lock().unwrap() = games;
        self
    }

    fn total(&self) -> u64 {
        self.files as u64 * self.file_size
    }
}

#[async_trait::async_trait]
impl Store for FakeStore {
    fn id(&self) -> StoreId {
        self.store_id
    }

    fn account_id(&self) -> String {
        self.account.clone()
    }

    async fn status(&self) -> AccountStatus {
        self.status.lock().unwrap().clone()
    }

    async fn logout(&self) -> Result<(), StoreError> {
        *self.status.lock().unwrap() = AccountStatus::NotLinked;
        Ok(())
    }

    async fn fetch_library(&self) -> Result<Vec<OwnedGame>, StoreError> {
        if !self.fetch_delay.is_zero() {
            tokio::time::sleep(self.fetch_delay).await;
        }
        if let Some(e) = self.library_error.lock().unwrap().take() {
            return Err(e);
        }
        Ok(self.library.lock().unwrap().clone())
    }

    async fn install(
        &self,
        game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<InstalledBuild, StoreError> {
        use std::sync::atomic::Ordering;
        let now = self.running_installs.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_running_installs.fetch_max(now, Ordering::SeqCst);
        let r = self.install_inner(game, dir, progress, cancel).await;
        self.running_installs.fetch_sub(1, Ordering::SeqCst);
        r
    }

    async fn verify(
        &self,
        _game: &GameKey,
        dir: &Path,
        _progress: ProgressSink,
        _cancel: CancellationToken,
    ) -> Result<VerifyReport, StoreError> {
        if let Some(e) = self.verify_error.lock().unwrap().take() {
            return Err(e);
        }
        let bad: Vec<String> = (0..self.files)
            .map(|i| format!("fake_{i}.bin"))
            .filter(|f| std::fs::metadata(dir.join(f)).map(|m| m.len() != self.file_size).unwrap_or(true))
            .collect();
        Ok(VerifyReport { ok: bad.is_empty(), bad_files: bad })
    }

    async fn latest_build(&self, _game: &GameKey) -> Result<String, StoreError> {
        Ok(self.build.clone())
    }

    async fn launch_spec(&self, _game: &GameKey, _dir: &Path) -> Result<LaunchSpec, StoreError> {
        if !self.launch_delay.is_zero() {
            tokio::time::sleep(self.launch_delay).await;
        }
        self.launch.lock().unwrap().clone().ok_or_else(|| StoreError::Other("no launch spec".into()))
    }
}

impl FakeStore {
    async fn install_inner(
        &self,
        _game: &GameKey,
        dir: &Path,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<InstalledBuild, StoreError> {
        self.install_calls.lock().unwrap().push(dir.to_path_buf());
        if !self.stubborn_delay.is_zero() {
            tokio::time::sleep(self.stubborn_delay).await;
        }
        std::fs::create_dir_all(dir).map_err(|e| StoreError::Other(e.to_string()))?;
        let total = self.total();
        let mut done = 0u64;
        for i in 0..self.files {
            let path = dir.join(format!("fake_{i}.bin"));
            let complete = std::fs::metadata(&path).map(|m| m.len() == self.file_size).unwrap_or(false);
            if !complete {
                if cancel.is_cancelled() {
                    return Err(StoreError::Cancelled);
                }
                if !self.step_delay.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(self.step_delay) => {}
                        _ = cancel.cancelled() => return Err(StoreError::Cancelled),
                    }
                }
                let fail = {
                    let mut f = self.fail_after_bytes.lock().unwrap();
                    match &*f {
                        Some((at, _)) if done + self.file_size > *at => f.take(),
                        _ => None,
                    }
                };
                if let Some((at, err)) = fail {
                    let _ = progress.send(Progress { bytes_done: at, bytes_total: total });
                    return Err(err);
                }
                std::fs::write(&path, vec![0u8; self.file_size as usize]).map_err(|e| StoreError::Other(e.to_string()))?;
            }
            done += self.file_size;
            let _ = progress.send(Progress { bytes_done: done, bytes_total: total });
        }
        Ok(InstalledBuild { build: self.build.clone(), size: total })
    }
}
