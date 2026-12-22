//! The download queue: one row per job in SQLite, `max_concurrent` running at once.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::disk::FreeSpace;
use super::throttle::Throttle;
use crate::db::{games, installs, queue, Connection};
use crate::store::{GameKey, Progress, Store, StoreError, StoreId, StoreResolver, NO_OWNER};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Active,
    Paused,
    Failed,
    Done,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Active => "active",
            JobState::Paused => "paused",
            JobState::Failed => "failed",
            JobState::Done => "done",
        }
    }

    fn parse(s: &str) -> JobState {
        match s {
            "active" => JobState::Active,
            "paused" => JobState::Paused,
            "failed" => JobState::Failed,
            "done" => JobState::Done,
            _ => JobState::Queued,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Install,
    Update,
    Repair,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Install => "install",
            JobKind::Update => "update",
            JobKind::Repair => "repair",
        }
    }

    pub fn parse(s: &str) -> Option<JobKind> {
        match s {
            "install" => Some(JobKind::Install),
            "update" => Some(JobKind::Update),
            "repair" => Some(JobKind::Repair),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JobView {
    pub id: i64,
    pub game: GameKey,
    pub title: String,
    pub state: JobState,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub error: Option<String>,
    pub kind: JobKind,
    pub dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
pub enum EnqueueError {
    #[error("not enough disk space: needs {needed} bytes, {available} free")]
    NotEnoughSpace { needed: u64, available: u64 },
    #[error("already in the download queue")]
    AlreadyQueued,
    #[error("No linked account owns this game — sign in to one that does")]
    NoOwner,
    #[error("{0}")]
    Db(String),
}

pub trait DownloadEvents: Send + Sync {
    fn job_changed(&self, job: &JobView);
}

#[derive(Clone, Debug)]
pub struct ManagerConfig {
    pub max_concurrent: u32,
    /// Waits between network retries; its length is the retry count.
    pub retry_backoff: Vec<Duration>,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        ManagerConfig {
            max_concurrent: 1,
            retry_backoff: vec![Duration::from_secs(2), Duration::from_secs(8), Duration::from_secs(30)],
        }
    }
}

/// Queue writes must not fail silently: a lost `failed`/`done` write leaves a stale row.
fn log_db<T>(what: &str, r: rusqlite::Result<T>) {
    if let Err(e) = r {
        tracing::error!(op = what, error = %e, "queue database write failed");
    }
}

const PROGRESS_WINDOW: Duration = Duration::from_millis(250);
const SPEED_WINDOW: Duration = Duration::from_secs(5);

/// 5-second moving average of download speed.
#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedMeter {
    fn push(&mut self, now: Instant, bytes_done: u64) {
        self.samples.push_back((now, bytes_done));
        while let Some(&(t, _)) = self.samples.front() {
            if now.duration_since(t) > SPEED_WINDOW && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn bps(&self) -> u64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, b0)), Some(&(t1, b1))) if t1 > t0 && b1 >= b0 => {
                ((b1 - b0) as f64 / t1.duration_since(t0).as_secs_f64()) as u64
            }
            _ => 0,
        }
    }
}

struct RunningJob {
    game: GameKey,
    generation: u64,
    cancel: CancellationToken,
    speed: Arc<Mutex<SpeedMeter>>,
}

struct Inner {
    resolve: StoreResolver,
    db: Arc<Mutex<Connection>>,
    events: Arc<dyn DownloadEvents>,
    free_space: Arc<dyn FreeSpace>,
    max_concurrent: AtomicU32,
    retry_backoff: Vec<Duration>,
    running: Mutex<HashMap<i64, RunningJob>>,
    next_generation: AtomicU64,
    /// Nothing starts while this is set.
    held: AtomicBool,
    /// Serializes scheduling decisions.
    pump_lock: Mutex<()>,
}

#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
}

impl DownloadManager {
    /// `resolve` picks the account (store) for a job: `(game, preferred account)`.
    pub fn new(
        resolve: StoreResolver,
        db: Arc<Mutex<Connection>>,
        events: Arc<dyn DownloadEvents>,
        free_space: Arc<dyn FreeSpace>,
        config: ManagerConfig,
    ) -> Self {
        DownloadManager {
            inner: Arc::new(Inner {
                resolve,
                db,
                events,
                free_space,
                max_concurrent: AtomicU32::new(config.max_concurrent.max(1)),
                retry_backoff: config.retry_backoff,
                running: Mutex::new(HashMap::new()),
                next_generation: AtomicU64::new(0),
                held: AtomicBool::new(false),
                pump_lock: Mutex::new(()),
            }),
        }
    }

    pub fn set_max_concurrent(&self, n: u32) {
        self.inner.max_concurrent.store(n.max(1), Ordering::SeqCst);
        self.inner.pump();
    }

    /// Queues a job. Installs use the first usable owner; updates and repairs prefer the account
    /// that installed the game. The chosen account is recorded on the queue row.
    pub async fn enqueue(&self, game: GameKey, dir: PathBuf, kind: JobKind) -> Result<i64, EnqueueError> {
        let preferred = match kind {
            JobKind::Install => None,
            JobKind::Update | JobKind::Repair => installs::get(&self.inner.db.lock().unwrap(), game.store.as_str(), &game.id)
                .ok()
                .flatten()
                .and_then(|i| i.account_id),
        };
        let store = (self.inner.resolve)(&game, preferred.as_deref()).ok_or(EnqueueError::NoOwner)?;
        let account_id = store.account_id();
        let id = {
            let conn = self.inner.db.lock().unwrap();
            let rows = queue::list_ordered(&conn).map_err(|e| EnqueueError::Db(e.to_string()))?;
            if rows.iter().any(|r| r.store == game.store.as_str() && r.store_game_id == game.id && r.state != "done") {
                return Err(EnqueueError::AlreadyQueued);
            }
            let size = games::list_by_store(&conn, game.store.as_str())
                .unwrap_or_default()
                .into_iter()
                .find(|g| g.store_game_id == game.id)
                .and_then(|g| g.install_size)
                .unwrap_or(0) as u64;
            if kind == JobKind::Install && size > 0 {
                let available = self.inner.free_space.available(&dir);
                if size > available {
                    return Err(EnqueueError::NotEnoughSpace { needed: size, available });
                }
            }
            let position = rows.iter().map(|r| r.position).max().map(|p| p + 1).unwrap_or(0);
            queue::insert(
                &conn,
                &queue::NewQueueRow {
                    store: game.store.as_str().into(),
                    store_game_id: game.id.clone(),
                    dir: dir.to_string_lossy().into_owned(),
                    position,
                    kind: kind.as_str().into(),
                    bytes_total: size as i64,
                    account_id: Some(account_id),
                },
            )
            .map_err(|e| EnqueueError::Db(e.to_string()))?
        };
        self.inner.emit(id);
        self.inner.pump();
        Ok(id)
    }

    pub fn pause(&self, id: i64) {
        let state = self.inner.row(id).map(|r| JobState::parse(&r.state));
        if !matches!(state, Some(JobState::Active | JobState::Queued)) {
            return;
        }
        self.inner.set_state(id, JobState::Paused, None);
        if let Some(job) = self.inner.running.lock().unwrap().get(&id) {
            job.cancel.cancel();
        }
        self.inner.emit(id);
        self.inner.pump();
    }

    /// Makes every download wait (running ones go back to the queue), or lets them carry on. True if
    /// it interrupted any.
    pub fn hold(&self, on: bool) -> bool {
        if self.inner.held.swap(on, Ordering::SeqCst) == on {
            return false;
        }
        if !on {
            self.inner.pump();
            return false;
        }
        let _guard = self.inner.pump_lock.lock().unwrap();
        let ids: Vec<i64> = self.inner.running.lock().unwrap().iter().filter(|(_, j)| !j.cancel.is_cancelled()).map(|(id, _)| *id).collect();
        for id in &ids {
            self.inner.set_state(*id, JobState::Queued, None);
            if let Some(job) = self.inner.running.lock().unwrap().get(id) {
                job.cancel.cancel();
            }
            self.inner.emit(*id);
        }
        !ids.is_empty()
    }

    pub fn resume(&self, id: i64) {
        let state = self.inner.row(id).map(|r| JobState::parse(&r.state));
        if !matches!(state, Some(JobState::Paused | JobState::Failed)) {
            return;
        }
        self.inner.set_state(id, JobState::Queued, None);
        self.inner.emit(id);
        self.inner.pump();
    }

    /// Removes the job from the queue. Files already downloaded are kept.
    pub fn cancel(&self, id: i64) {
        if let Some(job) = self.inner.running.lock().unwrap().get(&id) {
            job.cancel.cancel();
        }
        log_db("delete", queue::delete(&self.inner.db.lock().unwrap(), id));
        self.inner.pump();
    }

    /// Moves a job to `new_position` among the unfinished jobs.
    pub fn reorder(&self, id: i64, new_position: usize) {
        {
            let conn = self.inner.db.lock().unwrap();
            let mut ids: Vec<i64> = queue::list_ordered(&conn)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.state != "done")
                .map(|r| r.id)
                .collect();
            let Some(from) = ids.iter().position(|&x| x == id) else { return };
            let moved = ids.remove(from);
            ids.insert(new_position.min(ids.len()), moved);
            for (pos, jid) in ids.iter().enumerate() {
                log_db("set_position", queue::set_position(&conn, *jid, pos as i64));
            }
        }
        self.inner.emit(id);
    }

    /// Removes finished jobs from the list.
    pub fn clear_done(&self) {
        let conn = self.inner.db.lock().unwrap();
        for r in queue::list_ordered(&conn).unwrap_or_default().into_iter().filter(|r| r.state == "done") {
            log_db("delete", queue::delete(&conn, r.id));
        }
    }

    pub fn snapshot(&self) -> Vec<JobView> {
        let rows = queue::list_ordered(&self.inner.db.lock().unwrap()).unwrap_or_default();
        rows.into_iter().filter_map(|r| self.inner.view(&r)).collect()
    }

    /// Call once at startup: jobs that were running when WGL closed become Paused; queued ones start.
    pub async fn restore(&self) {
        {
            let conn = self.inner.db.lock().unwrap();
            for r in queue::list_ordered(&conn).unwrap_or_default() {
                if r.state == "active" {
                    log_db("update_state", queue::update_state(&conn, r.id, "paused", None));
                }
            }
        }
        self.inner.pump();
    }
}

/// Starts a job's task. `pump` is also reached from plain Tauri commands (Resume, Pause, Cancel,
/// reorder, settings), which run on the main thread with no Tokio runtime; there `tokio::spawn`
/// panics, so fall back to the app's async runtime.
fn spawn_job<F>(task: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(task);
        }
        Err(_) => {
            tauri::async_runtime::spawn(task);
        }
    }
}

impl Inner {
    fn row(&self, id: i64) -> Option<queue::QueueRow> {
        queue::list_ordered(&self.db.lock().unwrap()).ok()?.into_iter().find(|r| r.id == id)
    }

    fn set_state(&self, id: i64, state: JobState, error: Option<&str>) {
        log_db("update_state", queue::update_state(&self.db.lock().unwrap(), id, state.as_str(), error));
    }

    fn title(&self, store: &str, id: &str) -> String {
        games::list_by_store(&self.db.lock().unwrap(), store)
            .unwrap_or_default()
            .into_iter()
            .find(|g| g.store_game_id == id)
            .map(|g| g.title)
            .unwrap_or_else(|| id.to_string())
    }

    fn view(&self, r: &queue::QueueRow) -> Option<JobView> {
        let store = StoreId::parse(&r.store)?;
        let speed_bps = self
            .running
            .lock()
            .unwrap()
            .get(&r.id)
            .map(|j| j.speed.lock().unwrap().bps())
            .unwrap_or(0);
        let state = JobState::parse(&r.state);
        let remaining = (r.bytes_total - r.bytes_done).max(0) as u64;
        let eta_secs = (state == JobState::Active && speed_bps > 0).then(|| remaining / speed_bps);
        Some(JobView {
            id: r.id,
            game: GameKey { store, id: r.store_game_id.clone() },
            title: self.title(&r.store, &r.store_game_id),
            state,
            bytes_done: r.bytes_done.max(0) as u64,
            bytes_total: r.bytes_total.max(0) as u64,
            speed_bps: if state == JobState::Active { speed_bps } else { 0 },
            eta_secs,
            error: r.error.clone(),
            kind: JobKind::parse(&r.kind).unwrap_or(JobKind::Install),
            dir: r.dir.clone(),
        })
    }

    fn emit(&self, id: i64) {
        if let Some(view) = self.row(id).and_then(|r| self.view(&r)) {
            self.events.job_changed(&view);
        }
    }

    /// Starts queued jobs, in order, until `max_concurrent` are running.
    fn pump(self: &Arc<Self>) {
        let _guard = self.pump_lock.lock().unwrap();
        if self.held.load(Ordering::SeqCst) {
            return;
        }
        let rows = queue::list_ordered(&self.db.lock().unwrap()).unwrap_or_default();
        let max = self.max_concurrent.load(Ordering::SeqCst) as usize;
        for r in rows.into_iter().filter(|r| r.state == "queued") {
            {
                let running = self.running.lock().unwrap();
                if running.len() >= max {
                    return;
                }
                // A previous run of this job, or of the same game (cancelled and queued again),
                // is still winding down. It pumps again when it finishes.
                let same_game = |j: &RunningJob| j.game.store.as_str() == r.store && j.game.id == r.store_game_id;
                if running.contains_key(&r.id) || running.values().any(same_game) {
                    continue;
                }
            }
            self.start(r);
        }
    }

    fn start(self: &Arc<Self>, r: queue::QueueRow) {
        let Some(store_id) = StoreId::parse(&r.store) else { return };
        let game = GameKey { store: store_id, id: r.store_game_id.clone() };
        // The account that queued it, or another owner if it was removed or expired.
        let Some(store) = (self.resolve)(&game, r.account_id.as_deref()) else {
            self.set_state(r.id, JobState::Failed, Some(NO_OWNER));
            self.emit(r.id);
            return;
        };
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let speed = Arc::new(Mutex::new(SpeedMeter::default()));
        self.running.lock().unwrap().insert(r.id, RunningJob { game, generation, cancel: cancel.clone(), speed: speed.clone() });
        self.set_state(r.id, JobState::Active, None);
        self.emit(r.id);

        let inner = self.clone();
        spawn_job(async move {
            let id = r.id;
            let game = GameKey { store: store_id, id: r.store_game_id.clone() };
            let kind = JobKind::parse(&r.kind).unwrap_or(JobKind::Install);
            let result = inner.run(id, &*store, &game, PathBuf::from(&r.dir), kind, cancel, speed).await;
            // Read after the run: a token refresh may have given the account its real id.
            inner.finish(id, generation, &game, &r.dir, &store.account_id(), result);
        });
    }

    async fn run(
        self: &Arc<Self>,
        id: i64,
        store: &dyn Store,
        game: &GameKey,
        dir: PathBuf,
        kind: JobKind,
        cancel: CancellationToken,
        speed: Arc<Mutex<SpeedMeter>>,
    ) -> Result<crate::store::InstalledBuild, StoreError> {
        let mut attempt = 0;
        loop {
            let (tx, mut rx) = tokio::sync::watch::channel(Progress::default());
            let forwarder = {
                let inner = self.clone();
                let speed = speed.clone();
                tokio::spawn(async move {
                    let mut throttle = Throttle::new(PROGRESS_WINDOW);
                    while rx.changed().await.is_ok() {
                        let p = *rx.borrow_and_update();
                        let now = Instant::now();
                        speed.lock().unwrap().push(now, p.bytes_done);
                        if throttle.should_emit(now) {
                            log_db("update_progress", queue::update_progress(&inner.db.lock().unwrap(), id, p.bytes_done as i64, p.bytes_total as i64));
                            inner.emit(id);
                        }
                    }
                })
            };
            let last = tx.subscribe();
            // `tx` lives only inside this block, so it is always dropped before the forwarder is
            // awaited below (the forwarder ends when every sender is gone).
            let result = {
                let tx = tx;
                match kind {
                JobKind::Repair => match store.verify(game, &dir, tx.clone(), cancel.clone()).await {
                    Ok(report) if report.ok => {
                        // Nothing to fix; report the existing install as is.
                        let build = installs::get(&self.db.lock().unwrap(), game.store.as_str(), &game.id)
                            .ok()
                            .flatten()
                            .map(|i| crate::store::InstalledBuild { build: i.build, size: i.size as u64 });
                        match build {
                            Some(b) => Ok(b),
                            None => store.install(game, &dir, tx, cancel.clone()).await,
                        }
                    }
                    Ok(_) => store.install(game, &dir, tx, cancel.clone()).await,
                    Err(e) => Err(e),
                },
                JobKind::Install | JobKind::Update => store.install(game, &dir, tx, cancel.clone()).await,
                }
            };
            let _ = forwarder.await;
            // Final progress is always written, whatever the outcome.
            let p = *last.borrow();
            if p.bytes_total > 0 || p.bytes_done > 0 {
                log_db("update_progress", queue::update_progress(&self.db.lock().unwrap(), id, p.bytes_done as i64, p.bytes_total as i64));
            }
            match result {
                Err(StoreError::Network(e)) if attempt < self.retry_backoff.len() => {
                    tracing::warn!(job = id, attempt, error = %e, "network error, retrying");
                    let wait = self.retry_backoff[attempt];
                    attempt += 1;
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => continue,
                        _ = cancel.cancelled() => return Err(StoreError::Cancelled),
                    }
                }
                other => return other,
            }
        }
    }

    fn finish(
        self: &Arc<Self>,
        id: i64,
        generation: u64,
        game: &GameKey,
        dir: &str,
        account_id: &str,
        result: Result<crate::store::InstalledBuild, StoreError>,
    ) {
        match &result {
            Ok(build) => {
                let conn = self.db.lock().unwrap();
                log_db("installs_put", installs::put(
                    &conn,
                    &installs::InstallRow {
                        store: game.store.as_str().into(),
                        store_game_id: game.id.clone(),
                        path: dir.to_string(),
                        build: build.build.clone(),
                        size: build.size as i64,
                        account_id: Some(account_id.to_string()),
                    },
                ));
                log_db("update_progress", queue::update_progress(&conn, id, build.size as i64, build.size as i64));
                log_db("update_state", queue::update_state(&conn, id, "done", None));
            }
            // Pause or cancel already set (or removed) the row.
            Err(StoreError::Cancelled) => {}
            Err(e @ (StoreError::DiskFull | StoreError::Network(_))) => {
                self.set_state(id, JobState::Paused, Some(&e.to_string()));
            }
            Err(e) => {
                tracing::error!(job = id, error = %e, "download failed");
                self.set_state(id, JobState::Failed, Some(&e.to_string()));
            }
        }
        {
            let mut running = self.running.lock().unwrap();
            if running.get(&id).map(|j| j.generation) == Some(generation) {
                running.remove(&id);
            }
        }
        self.emit(id);
        self.pump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{games, installs, open_in_memory, queue};
    use crate::downloads::disk::FreeSpace;
    use crate::store::fake::FakeStore;
    use crate::store::{GameKey, StoreError, StoreId};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct Fixed(u64);
    impl FreeSpace for Fixed {
        fn available(&self, _p: &Path) -> u64 {
            self.0
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<JobView>>);
    impl DownloadEvents for Recorder {
        fn job_changed(&self, job: &JobView) {
            self.0.lock().unwrap().push(job.clone());
        }
    }

    struct Rig {
        store: Arc<FakeStore>,
        mgr: DownloadManager,
        db: Arc<Mutex<crate::db::Connection>>,
        tmp: tempfile::TempDir,
    }

    fn rig_with(store: FakeStore, free: u64) -> Rig {
        let store = Arc::new(store);
        let db = Arc::new(Mutex::new(open_in_memory().unwrap()));
        {
            let conn = db.lock().unwrap();
            let rows: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|id| games::GameRow {
                    store: "epic".into(),
                    store_game_id: id.to_string(),
                    title: format!("Game {id}"),
                    art_url: None,
                    install_size: Some(1000),
                    third_party: None,
                    extra_json: None,
                    owners: Vec::new(),
                })
                .collect();
            games::upsert_many(&conn, &rows).unwrap();
        }
        let s: Arc<dyn crate::store::Store> = store.clone();
        let resolve: crate::store::StoreResolver = Arc::new(move |_: &GameKey, _: Option<&str>| Some(s.clone()));
        let config = ManagerConfig { max_concurrent: 1, retry_backoff: vec![Duration::from_millis(10); 3] };
        let mgr = DownloadManager::new(resolve, db.clone(), Arc::new(Recorder::default()), Arc::new(Fixed(free)), config);
        Rig { store, mgr, db, tmp: tempfile::tempdir().unwrap() }
    }

    fn rig() -> Rig {
        let mut s = FakeStore::new(StoreId::Epic);
        s.step_delay = Duration::from_millis(30);
        rig_with(s, u64::MAX)
    }

    fn key(id: &str) -> GameKey {
        GameKey { store: StoreId::Epic, id: id.into() }
    }

    impl Rig {
        fn dir(&self, id: &str) -> PathBuf {
            self.tmp.path().join(id)
        }

        fn state(&self, id: i64) -> JobState {
            self.mgr.snapshot().into_iter().find(|j| j.id == id).map(|j| j.state).unwrap()
        }

        async fn wait_for(&self, id: i64, want: JobState) -> JobView {
            for _ in 0..500 {
                if let Some(j) = self.mgr.snapshot().into_iter().find(|j| j.id == id) {
                    if j.state == want {
                        return j;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("job {id} never reached {want:?}; now {:?}", self.mgr.snapshot());
        }
    }

    #[tokio::test]
    async fn only_one_job_runs_at_a_time_by_default() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        let b = r.mgr.enqueue(key("b"), r.dir("b"), JobKind::Install).await.unwrap();
        assert_eq!(r.state(a), JobState::Active);
        assert_eq!(r.state(b), JobState::Queued);
        r.wait_for(b, JobState::Done).await;
    }

    #[tokio::test]
    async fn pause_then_resume_finishes_and_records_the_install() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.mgr.pause(a);
        assert_eq!(r.state(a), JobState::Paused);
        r.mgr.resume(a);
        let done = r.wait_for(a, JobState::Done).await;
        assert_eq!(done.bytes_done, 1000);
        let inst = installs::get(&r.db.lock().unwrap(), "epic", "a").unwrap().unwrap();
        assert_eq!(inst.build, "1.0");
        assert_eq!(inst.path, r.dir("a").to_string_lossy());
    }

    #[tokio::test]
    async fn held_downloads_wait_in_the_queue_and_then_carry_on() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.wait_for(a, JobState::Active).await;
        assert!(r.mgr.hold(true), "one was running");
        assert!(!r.mgr.hold(true), "already held");
        let b = r.mgr.enqueue(key("b"), r.dir("b"), JobKind::Install).await.unwrap();
        r.mgr.pause(b);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!((r.state(a), r.state(b)), (JobState::Queued, JobState::Paused));
        r.mgr.hold(false);
        r.wait_for(a, JobState::Done).await;
        assert_eq!(r.state(b), JobState::Paused, "one the user paused stays paused");
    }

    #[tokio::test]
    async fn reordered_job_runs_next() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        let b = r.mgr.enqueue(key("b"), r.dir("b"), JobKind::Install).await.unwrap();
        let c = r.mgr.enqueue(key("c"), r.dir("c"), JobKind::Install).await.unwrap();
        r.mgr.reorder(c, 0);
        r.wait_for(a, JobState::Done).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(r.state(c), JobState::Active);
        assert_eq!(r.state(b), JobState::Queued);
        r.wait_for(b, JobState::Done).await;
    }

    #[tokio::test]
    async fn enqueue_refuses_when_the_game_does_not_fit() {
        let r = rig_with(FakeStore::new(StoreId::Epic), 500);
        let err = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap_err();
        assert_eq!(err, EnqueueError::NotEnoughSpace { needed: 1000, available: 500 });
        assert!(r.mgr.snapshot().is_empty());
    }

    #[tokio::test]
    async fn enqueue_refuses_a_game_already_in_the_queue() {
        let r = rig();
        r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        let err = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap_err();
        assert_eq!(err, EnqueueError::AlreadyQueued);
    }

    #[tokio::test]
    async fn disk_full_mid_download_pauses_and_keeps_progress() {
        let s = FakeStore::new(StoreId::Epic);
        *s.fail_after_bytes.lock().unwrap() = Some((500, StoreError::DiskFull));
        let r = rig_with(s, u64::MAX);
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        let j = r.wait_for(a, JobState::Paused).await;
        assert_eq!(j.error.as_deref(), Some("not enough disk space"));
        assert_eq!(j.bytes_done, 500);
        assert_eq!(queue::list_ordered(&r.db.lock().unwrap()).unwrap()[0].bytes_done, 500);
        assert!(r.dir("a").join("fake_0.bin").exists());
    }

    #[tokio::test]
    async fn network_errors_retry_before_pausing() {
        let s = FakeStore::new(StoreId::Epic);
        *s.fail_after_bytes.lock().unwrap() = Some((0, StoreError::Network("reset".into())));
        let r = rig_with(s, u64::MAX);
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.wait_for(a, JobState::Done).await;
        assert_eq!(r.store.install_calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn expired_auth_fails_the_job() {
        let s = FakeStore::new(StoreId::Epic);
        *s.fail_after_bytes.lock().unwrap() = Some((0, StoreError::AuthExpired));
        let r = rig_with(s, u64::MAX);
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        let j = r.wait_for(a, JobState::Failed).await;
        assert_eq!(j.error.as_deref(), Some("sign in again"));
    }

    #[tokio::test]
    async fn an_install_that_fails_with_other_persists_failed_and_the_message_in_the_db() {
        let s = FakeStore::new(StoreId::Epic);
        *s.fail_after_bytes.lock().unwrap() = Some((0, StoreError::Other("GOG has no Windows build of this game".into())));
        let r = rig_with(s, u64::MAX);
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.wait_for(a, JobState::Failed).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let row = queue::list_ordered(&r.db.lock().unwrap()).unwrap().into_iter().find(|q| q.id == a).unwrap();
        assert_eq!((row.state.as_str(), row.error.as_deref()), ("failed", Some("GOG has no Windows build of this game")));
        assert!(r.mgr.inner.running.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restore_turns_active_rows_into_paused_and_resume_reuses_the_dir() {
        let r = rig();
        let dir = r.dir("a");
        let id = {
            let conn = r.db.lock().unwrap();
            let id = queue::insert(
                &conn,
                &queue::NewQueueRow {
                    store: "epic".into(),
                    store_game_id: "a".into(),
                    dir: dir.to_string_lossy().into(),
                    position: 0,
                    kind: "install".into(),
                    bytes_total: 1000,
                    account_id: None,
                },
            )
            .unwrap();
            queue::update_state(&conn, id, "active", None).unwrap();
            id
        };
        r.mgr.restore().await;
        assert_eq!(r.state(id), JobState::Paused);
        r.mgr.resume(id);
        r.wait_for(id, JobState::Done).await;
        assert_eq!(r.store.install_calls.lock().unwrap()[0], dir);
    }

    /// Tauri runs plain (non-async) commands such as Resume on the main thread, which has no Tokio
    /// runtime. Starting the job from there must not panic (a panic closes the release build).
    #[tokio::test]
    async fn resume_from_a_thread_without_a_runtime_starts_the_job() {
        let r = rig();
        let id = queue::insert(
            &r.db.lock().unwrap(),
            &queue::NewQueueRow {
                store: "epic".into(),
                store_game_id: "a".into(),
                dir: r.dir("a").to_string_lossy().into(),
                position: 0,
                kind: "install".into(),
                bytes_total: 1000,
                account_id: None,
            },
        )
        .unwrap();
        queue::update_state(&r.db.lock().unwrap(), id, "paused", None).unwrap();
        let mgr = r.mgr.clone();
        let joined = std::thread::spawn(move || mgr.resume(id)).join();
        assert!(joined.is_ok(), "resume panicked outside a Tokio runtime");
        r.wait_for(id, JobState::Done).await;
    }

    #[tokio::test]
    async fn queued_rows_start_after_restore() {
        let r = rig();
        let dir = r.dir("a");
        let id = queue::insert(
            &r.db.lock().unwrap(),
            &queue::NewQueueRow {
                store: "epic".into(),
                store_game_id: "a".into(),
                dir: dir.to_string_lossy().into(),
                position: 0,
                kind: "install".into(),
                bytes_total: 1000,
                account_id: None,
            },
        )
        .unwrap();
        r.mgr.restore().await;
        r.wait_for(id, JobState::Done).await;
        assert_eq!(r.store.install_calls.lock().unwrap()[0], dir);
    }

    #[tokio::test]
    async fn cancel_removes_the_job_but_keeps_files() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        r.mgr.cancel(a);
        assert!(r.mgr.snapshot().iter().all(|j| j.id != a));
        assert!(r.dir("a").join("fake_0.bin").exists());
    }

    fn installed(r: &Rig, id: &str) {
        installs::put(
            &r.db.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: id.into(), path: r.dir(id).to_string_lossy().into(), build: "1.0".into(), size: 1000, account_id: None },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn repair_with_a_clean_verify_finishes_and_frees_the_queue() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.wait_for(a, JobState::Done).await;
        installed(&r, "a");
        let rep = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Repair).await.unwrap();
        r.wait_for(rep, JobState::Done).await;
        // The queue still moves afterwards.
        let b = r.mgr.enqueue(key("b"), r.dir("b"), JobKind::Install).await.unwrap();
        r.wait_for(b, JobState::Done).await;
    }

    #[tokio::test]
    async fn repair_whose_verify_fails_does_not_wedge_the_queue() {
        let r = rig();
        installed(&r, "a");
        *r.store.verify_error.lock().unwrap() = Some(StoreError::AuthExpired);
        let rep = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Repair).await.unwrap();
        r.wait_for(rep, JobState::Failed).await;
        let b = r.mgr.enqueue(key("b"), r.dir("b"), JobKind::Install).await.unwrap();
        r.wait_for(b, JobState::Done).await;
    }

    #[tokio::test]
    async fn cancel_then_requeue_never_runs_two_installs_of_one_game() {
        let mut s = FakeStore::new(StoreId::Epic);
        s.stubborn_delay = Duration::from_millis(150);
        let r = rig_with(s, u64::MAX);
        r.mgr.set_max_concurrent(2);
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        r.mgr.cancel(a);
        let a2 = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        r.wait_for(a2, JobState::Done).await;
        assert_eq!(r.store.max_running_installs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn updates_prefer_the_installing_account_and_finished_jobs_record_the_account_used() {
        let r = rig();
        let seen: Arc<Mutex<Vec<Option<String>>>> = Default::default();
        let (s, seen2): (Arc<dyn crate::store::Store>, _) = (r.store.clone(), seen.clone());
        let resolve: crate::store::StoreResolver = Arc::new(move |_: &GameKey, p: Option<&str>| {
            seen2.lock().unwrap().push(p.map(str::to_string));
            Some(s.clone())
        });
        let mgr = DownloadManager::new(resolve, r.db.clone(), Arc::new(Recorder::default()), Arc::new(Fixed(u64::MAX)), ManagerConfig::default());
        installs::put(
            &r.db.lock().unwrap(),
            &installs::InstallRow { store: "epic".into(), store_game_id: "a".into(), path: r.dir("a").to_string_lossy().into(), build: "0.9".into(), size: 1, account_id: Some("acc7".into()) },
        )
        .unwrap();
        let id = mgr.enqueue(key("a"), r.dir("a"), JobKind::Update).await.unwrap();
        for _ in 0..500 {
            if mgr.snapshot().iter().any(|j| j.id == id && j.state == JobState::Done) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // enqueue asked for the installing account; the job then asked for the account it queued with.
        assert_eq!(seen.lock().unwrap()[..2], [Some("acc7".to_string()), Some("fake".to_string())]);
        let queued = queue::list_ordered(&r.db.lock().unwrap()).unwrap().into_iter().find(|q| q.id == id).unwrap();
        assert_eq!(queued.account_id.as_deref(), Some("fake"));
        let inst = installs::get(&r.db.lock().unwrap(), "epic", "a").unwrap().unwrap();
        assert_eq!((inst.build.as_str(), inst.account_id.as_deref()), ("1.0", Some("fake")));
    }

    #[tokio::test]
    async fn a_queued_job_with_no_usable_account_fails_with_the_sign_in_message() {
        let r = rig();
        let resolve: crate::store::StoreResolver = Arc::new(|_: &GameKey, _: Option<&str>| None);
        let mgr = DownloadManager::new(resolve, r.db.clone(), Arc::new(Recorder::default()), Arc::new(Fixed(u64::MAX)), ManagerConfig::default());
        let id = queue::insert(
            &r.db.lock().unwrap(),
            &queue::NewQueueRow { store: "epic".into(), store_game_id: "a".into(), dir: "d".into(), position: 0, kind: "install".into(), bytes_total: 1, account_id: Some("gone".into()) },
        )
        .unwrap();
        mgr.set_max_concurrent(1); // pumps the queue
        let j = mgr.snapshot().into_iter().find(|j| j.id == id).unwrap();
        assert_eq!(j.state, JobState::Failed);
        assert_eq!(j.error.as_deref(), Some(crate::store::NO_OWNER));
    }

    #[tokio::test]
    async fn snapshot_carries_the_title() {
        let r = rig();
        let a = r.mgr.enqueue(key("a"), r.dir("a"), JobKind::Install).await.unwrap();
        assert_eq!(r.mgr.snapshot().into_iter().find(|j| j.id == a).unwrap().title, "Game a");
    }
}
