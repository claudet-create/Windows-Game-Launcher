//! The install loop both store engines share: resume from the journal, keep unchanged files on
//! update, check free space before fetching, assemble files from chunks through the capped cache,
//! check each file's hash, then rename it from `.wgl-part` into place.
//!
//! A store engine turns its manifest into a [`Plan`] (files made of parts of numbered chunks) and
//! supplies a [`ChunkFetcher`] that downloads and unpacks chunk `i`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures::StreamExt;
use sha1::Digest;
use tokio_util::sync::CancellationToken;

use super::cache::ChunkCache;
use super::journal::{load_journal, save_journal, Journal};
use super::paths::{long_path, part_path, safe_join};
use super::{io_err, EngineEnv};
use crate::downloads::RateLimiter;
use crate::store::{InstalledBuild, Progress, ProgressSink, StoreError, VerifyReport};

const PARALLEL_CHUNKS: usize = 8;
const JOURNAL_SAVE_EVERY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlgo {
    Sha1,
    Md5,
    Sha256,
    /// WGL can't check the contents, only the size. The digest is what the store calls this version.
    SizeOnly,
}

enum Hasher {
    Sha1(sha1::Sha1),
    Md5(md5::Md5),
    Sha256(sha2::Sha256),
    SizeOnly,
}

impl Hasher {
    fn new(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Sha1 => Hasher::Sha1(sha1::Sha1::new()),
            HashAlgo::Md5 => Hasher::Md5(md5::Md5::new()),
            HashAlgo::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
            HashAlgo::SizeOnly => Hasher::SizeOnly,
        }
    }

    fn update(&mut self, b: &[u8]) {
        match self {
            Hasher::Sha1(h) => h.update(b),
            Hasher::Md5(h) => h.update(b),
            Hasher::Sha256(h) => h.update(b),
            Hasher::SizeOnly => {}
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Hasher::Sha1(h) => h.finalize().to_vec(),
            Hasher::Md5(h) => h.finalize().to_vec(),
            Hasher::Sha256(h) => h.finalize().to_vec(),
            Hasher::SizeOnly => Vec::new(),
        }
    }
}

/// What a finished file must hash to: consecutive byte ranges `(length, digest)` covering the
/// whole file (one range for a whole-file hash).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileCheck {
    pub algo: HashAlgo,
    pub segments: Vec<(u64, Vec<u8>)>,
}

impl FileCheck {
    pub fn whole(algo: HashAlgo, size: u64, digest: Vec<u8>) -> Self {
        FileCheck { algo, segments: vec![(size, digest)] }
    }

    /// Stored in the journal so an update can tell an unchanged file without reading it.
    pub fn id(&self) -> String {
        self.segments.iter().map(|(_, d)| hex::encode(d)).collect::<Vec<_>>().join(":")
    }

    fn checker(&self) -> SegmentChecker<'_> {
        SegmentChecker { check: self, seg: 0, left: self.segments.first().map(|s| s.0).unwrap_or(0), h: Hasher::new(self.algo), ok: true, extra: false }
    }
}

/// Feeds file bytes through the ranges of a [`FileCheck`].
struct SegmentChecker<'a> {
    check: &'a FileCheck,
    seg: usize,
    left: u64,
    h: Hasher,
    ok: bool,
    extra: bool,
}

impl SegmentChecker<'_> {
    fn close_finished(&mut self) {
        while self.seg < self.check.segments.len() && self.left == 0 {
            let h = std::mem::replace(&mut self.h, Hasher::new(self.check.algo));
            if self.check.algo != HashAlgo::SizeOnly && h.finish() != self.check.segments[self.seg].1 {
                self.ok = false;
            }
            self.seg += 1;
            self.left = self.check.segments.get(self.seg).map(|s| s.0).unwrap_or(0);
        }
    }

    fn feed(&mut self, mut b: &[u8]) {
        while !b.is_empty() {
            self.close_finished();
            if self.seg >= self.check.segments.len() {
                self.extra = true;
                return;
            }
            let n = (self.left as usize).min(b.len());
            self.h.update(&b[..n]);
            self.left -= n as u64;
            b = &b[n..];
        }
    }

    fn finish(mut self) -> bool {
        self.close_finished();
        self.ok && !self.extra && self.seg == self.check.segments.len()
    }
}

/// Bytes `offset..offset+size` of chunk number `chunk`.
#[derive(Clone, Debug)]
pub struct Part {
    pub chunk: usize,
    pub offset: usize,
    pub size: usize,
}

#[derive(Clone, Debug)]
pub struct PlanFile {
    pub path: String,
    pub size: u64,
    pub check: FileCheck,
    pub parts: Vec<Part>,
    /// The player's to change (settings): downloaded only when missing, and never called damaged.
    pub keep: bool,
}

/// One build's files, in a store-neutral form.
#[derive(Clone, Debug)]
pub struct Plan {
    pub build: String,
    pub files: Vec<PlanFile>,
}

impl Plan {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

#[async_trait::async_trait]
pub trait ChunkFetcher: Send + Sync {
    /// Downloads chunk `chunk` as sent (its size counts against the speed limit).
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError>;
    /// Unpacks a downloaded chunk and checks its hash.
    fn decode(&self, chunk: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError>;
}

fn check_file_blocking(path: &Path, check: &FileCheck) -> std::io::Result<bool> {
    let mut f = std::fs::File::open(path)?;
    let mut c = check.checker();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        c.feed(&buf[..n]);
    }
    Ok(c.finish())
}

/// True if `path` exists with the expected size and hashes.
async fn file_matches(path: PathBuf, size: u64, check: &FileCheck) -> bool {
    match std::fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() == size => {
            let check = check.clone();
            tokio::task::spawn_blocking(move || check_file_blocking(&path, &check).unwrap_or(false))
                .await
                .unwrap_or(false)
        }
        _ => false,
    }
}

async fn fetch_chunk(
    fetcher: &dyn ChunkFetcher,
    limiter: &RateLimiter,
    chunk: usize,
) -> Result<(usize, Vec<u8>), StoreError> {
    let raw = fetcher.download(chunk).await?;
    limiter.take(raw.len()).await;
    Ok((chunk, fetcher.decode(chunk, raw)?))
}

pub async fn install(
    plan: &Plan,
    dir: &Path,
    fetcher: &dyn ChunkFetcher,
    progress: ProgressSink,
    cancel: CancellationToken,
    env: &EngineEnv<'_>,
) -> Result<InstalledBuild, StoreError> {
    let limiter = env.limiter;
    let files = &plan.files;
    // Validate every path before writing anything.
    let targets: Vec<PathBuf> = files.iter().map(|f| safe_join(dir, &f.path)).collect::<Result<_, _>>()?;
    std::fs::create_dir_all(long_path(dir.to_path_buf())).map_err(io_err)?;

    let size_ok = |i: usize| std::fs::metadata(&targets[i]).map(|md| md.len() == files[i].size).unwrap_or(false);
    let mut journal = load_journal(dir);
    if journal.build != plan.build {
        // Windows sees names that differ only in case as one file.
        let new_paths: HashSet<String> = files.iter().map(|f| f.path.to_lowercase()).collect();
        let mut remove: Vec<String> = journal.done.iter().filter(|p| !new_paths.contains(&p.to_lowercase())).cloned().collect();
        remove.extend(journal.remove.drain(..).filter(|p| !new_paths.contains(&p.to_lowercase())));
        // Files whose checksum didn't change between builds are kept as they are, unread.
        let mut next = Journal { build: plan.build.clone(), remove, ..Default::default() };
        for (i, f) in files.iter().enumerate() {
            let id = f.check.id();
            if journal.done.contains(&f.path) && journal.hashes.get(&f.path) == Some(&id) && size_ok(i) {
                next.done.insert(f.path.clone());
                next.hashes.insert(f.path.clone(), id);
            }
        }
        journal = next;
        save_journal(dir, &journal)?;
    }

    let total = plan.total_size();
    let mut done_bytes = 0u64;
    let mut pending = Vec::new();
    let mut last_report = Instant::now();
    for (i, f) in files.iter().enumerate() {
        if cancel.is_cancelled() {
            save_journal(dir, &journal)?;
            return Err(StoreError::Cancelled);
        }
        if f.keep && targets[i].is_file() {
            journal.done.insert(f.path.clone());
            done_bytes += f.size;
        } else if journal.done.contains(&f.path) && size_ok(i) {
            done_bytes += f.size;
        } else if f.check.algo != HashAlgo::SizeOnly && file_matches(targets[i].clone(), f.size, &f.check).await {
            // Already on disk from an earlier build or install: keep it.
            journal.done.insert(f.path.clone());
            journal.hashes.insert(f.path.clone(), f.check.id());
            done_bytes += f.size;
        } else {
            pending.push(i);
        }
        if last_report.elapsed() >= Duration::from_millis(250) {
            let _ = progress.send(Progress { bytes_done: done_bytes, bytes_total: total });
            last_report = Instant::now();
        }
    }
    let _ = progress.send(Progress { bytes_done: done_bytes, bytes_total: total });

    // Refuse to start a download that can't fit (only what's left to fetch counts).
    let needed: u64 = pending.iter().map(|&i| files[i].size).sum();
    if needed > 0 && needed > env.free_space.available(dir) {
        save_journal(dir, &journal)?;
        return Err(StoreError::DiskFull);
    }

    // Chunks in order of first use, with how many parts still need each one.
    let mut uses: HashMap<usize, usize> = HashMap::new();
    let mut order = Vec::new();
    for &i in &pending {
        for p in &files[i].parts {
            let e = uses.entry(p.chunk).or_insert(0);
            if *e == 0 {
                order.push(p.chunk);
            }
            *e += 1;
        }
    }
    let mut stream = futures::stream::iter(order).map(|c| fetch_chunk(fetcher, limiter, c)).buffered(PARALLEL_CHUNKS);
    let mut cache: ChunkCache<usize> = ChunkCache::new(env.cache_cap);
    let mut pulled: HashSet<usize> = HashSet::new();
    let mut last_save = Instant::now();

    let result: Result<(), StoreError> = async {
        for &i in &pending {
            let f = &files[i];
            let target = &targets[i];
            if cancel.is_cancelled() {
                return Err(StoreError::Cancelled);
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(io_err)?;
            }
            let part = part_path(target);
            let written: Result<(), StoreError> = async {
                let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&part).map_err(io_err)?);
                let mut checker = f.check.checker();
                for p in &f.parts {
                    if cancel.is_cancelled() {
                        return Err(StoreError::Cancelled);
                    }
                    let data = match cache.get(&p.chunk) {
                        Some(d) => d,
                        None if !pulled.contains(&p.chunk) => {
                            // Not fetched yet: take chunks from the download stream until this one arrives.
                            loop {
                                let next = tokio::select! {
                                    n = stream.next() => n,
                                    _ = cancel.cancelled() => return Err(StoreError::Cancelled),
                                };
                                let (c, data) = next.ok_or_else(|| StoreError::Corrupt("chunk stream ended early".into()))??;
                                pulled.insert(c);
                                let data = std::sync::Arc::new(data);
                                if c == p.chunk {
                                    break data;
                                }
                                cache.insert(c, data);
                            }
                        }
                        None => {
                            // Fetched before but dropped to stay under the memory cap: fetch it again.
                            let fetch = fetch_chunk(fetcher, limiter, p.chunk);
                            let (_, data) = tokio::select! {
                                r = fetch => r?,
                                _ = cancel.cancelled() => return Err(StoreError::Cancelled),
                            };
                            std::sync::Arc::new(data)
                        }
                    };
                    let slice = data
                        .get(p.offset..p.offset + p.size)
                        .ok_or_else(|| StoreError::Corrupt(format!("{} points past the end of a chunk", f.path)))?;
                    out.write_all(slice).map_err(io_err)?;
                    checker.feed(slice);
                    done_bytes += p.size as u64;
                    let _ = progress.send(Progress { bytes_done: done_bytes, bytes_total: total });
                    let left = uses.get_mut(&p.chunk).unwrap();
                    *left -= 1;
                    if *left == 0 {
                        cache.remove(&p.chunk);
                    } else {
                        cache.insert(p.chunk, data);
                    }
                }
                out.flush().map_err(io_err)?;
                drop(out);
                if !checker.finish() {
                    return Err(StoreError::Corrupt(format!("{} failed its hash check", f.path)));
                }
                Ok(())
            }
            .await;
            if let Err(e) = written {
                // A part file is never resumed, so don't leave one behind.
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
            if target.exists() {
                std::fs::remove_file(target).map_err(io_err)?;
            }
            std::fs::rename(&part, target).map_err(io_err)?;
            journal.done.insert(f.path.clone());
            journal.hashes.insert(f.path.clone(), f.check.id());
            if last_save.elapsed() >= JOURNAL_SAVE_EVERY {
                save_journal(dir, &journal)?;
                last_save = Instant::now();
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    .await;

    save_journal(dir, &journal)?;
    result?;

    for rel in std::mem::take(&mut journal.remove) {
        if let Ok(p) = safe_join(dir, &rel) {
            let _ = std::fs::remove_file(p);
        }
    }
    save_journal(dir, &journal)?;
    Ok(InstalledBuild { build: plan.build.clone(), size: total })
}

pub async fn verify(
    plan: &Plan,
    dir: &Path,
    progress: ProgressSink,
    cancel: CancellationToken,
) -> Result<VerifyReport, StoreError> {
    let total = plan.total_size();
    let mut done = 0u64;
    let mut bad = Vec::new();
    for f in &plan.files {
        if cancel.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        let target = safe_join(dir, &f.path)?;
        if !(f.keep && target.is_file()) && !file_matches(target, f.size, &f.check).await {
            bad.push(f.path.clone());
        }
        done += f.size;
        let _ = progress.send(Progress { bytes_done: done, bytes_total: total });
    }
    Ok(VerifyReport { ok: bad.is_empty(), bad_files: bad })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md5(b: &[u8]) -> Vec<u8> {
        md5::Md5::digest(b).to_vec()
    }

    fn run(check: &FileCheck, pieces: &[&[u8]]) -> bool {
        let mut c = check.checker();
        for p in pieces {
            c.feed(p);
        }
        c.finish()
    }

    #[test]
    fn segment_checks_match_across_any_feed_boundaries() {
        let check = FileCheck { algo: HashAlgo::Md5, segments: vec![(3, md5(b"abc")), (2, md5(b"de"))] };
        assert!(run(&check, &[b"abcde"]));
        assert!(run(&check, &[b"a", b"bcd", b"e"]));
        assert!(!run(&check, &[b"abcdX"]));
        assert!(!run(&check, &[b"abcd"]), "short input must fail");
        assert!(!run(&check, &[b"abcdef"]), "extra input must fail");
        assert_eq!(check.id(), format!("{}:{}", hex::encode(md5(b"abc")), hex::encode(md5(b"de"))));
        let whole = FileCheck::whole(HashAlgo::Sha1, 2, sha1::Sha1::digest(b"hi").to_vec());
        assert!(run(&whole, &[b"h", b"i"]));
        assert_eq!(whole.id(), hex::encode(sha1::Sha1::digest(b"hi")));
        assert!(run(&FileCheck { algo: HashAlgo::Md5, segments: vec![] }, &[]));
    }

    struct Bytes(Vec<u8>);

    #[async_trait::async_trait]
    impl ChunkFetcher for Bytes {
        async fn download(&self, _: usize) -> Result<Vec<u8>, StoreError> {
            Ok(self.0.clone())
        }
        fn decode(&self, _: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
            Ok(raw)
        }
    }

    async fn put(dir: &Path, build: &str, path: &str, data: &[u8]) {
        put_as(dir, build, path, data, false).await
    }

    async fn put_as(dir: &Path, build: &str, path: &str, data: &[u8], keep: bool) {
        let check = FileCheck::whole(HashAlgo::Md5, data.len() as u64, md5(data));
        let plan = Plan { build: build.into(), files: vec![PlanFile { path: path.into(), size: data.len() as u64, check, parts: vec![Part { chunk: 0, offset: 0, size: data.len() }], keep }] };
        let limiter = RateLimiter::new(None);
        let env = EngineEnv { limiter: &limiter, free_space: &crate::downloads::disk::RealFreeSpace, cache_cap: 1 << 20 };
        install(&plan, dir, &Bytes(data.to_vec()), tokio::sync::watch::channel(Default::default()).0, CancellationToken::new(), &env).await.unwrap();
    }

    #[tokio::test]
    async fn the_players_own_settings_survive_updates_and_repairs() {
        let dir = tempfile::tempdir().unwrap();
        put_as(dir.path(), "1", "settings.ini", b"default", true).await;
        std::fs::write(dir.path().join("settings.ini"), b"mine").unwrap();
        put_as(dir.path(), "2", "settings.ini", b"new default", true).await;
        assert_eq!(std::fs::read(dir.path().join("settings.ini")).unwrap(), b"mine");
        std::fs::remove_file(dir.path().join("settings.ini")).unwrap();
        put_as(dir.path(), "2", "settings.ini", b"new default", true).await;
        assert_eq!(std::fs::read(dir.path().join("settings.ini")).unwrap(), b"new default");
    }

    #[tokio::test]
    async fn an_update_that_only_changes_a_names_case_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "1", "Data/Foo.pak", b"old").await;
        put(dir.path(), "2", "data/foo.pak", b"newer").await;
        assert_eq!(std::fs::read(dir.path().join("data/foo.pak")).unwrap(), b"newer");
        put(dir.path(), "3", "other.pak", b"x").await;
        assert!(!dir.path().join("data/foo.pak").exists(), "files a build drops still go");
    }
}
