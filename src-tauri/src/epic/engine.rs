//! Turns an Epic manifest into files on disk: chunk download, assembly, SHA-1 checks, resume.
//!
//! The install loop itself is the shared one in `crate::install::engine`: every file is written to
//! `<name>.wgl-part` and renamed only once its SHA-1 matches, so a file with its final name is
//! always complete. `<dir>\.wgl\journal.json` lists finished files.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use sha1::{Digest, Sha1};
use tokio_util::sync::CancellationToken;

use super::manifest::{chunk_path, decode_chunk, ChunkInfo, Guid, Manifest};
use crate::install::engine::{self as shared, ChunkFetcher, FileCheck, HashAlgo, Part, Plan, PlanFile};
use crate::install::EngineEnv;
use crate::store::{InstalledBuild, ProgressSink, StoreError, VerifyReport};

#[async_trait::async_trait]
pub trait ChunkSource: Send + Sync {
    /// Returns the raw chunk file (header + data).
    async fn fetch(&self, manifest: &Manifest, chunk: &ChunkInfo) -> Result<Vec<u8>, StoreError>;
}

/// Downloads chunks from Epic's CDN, trying each base URL in turn.
pub struct CdnChunkSource {
    pub http: reqwest::Client,
    pub base_urls: Vec<String>,
}

#[async_trait::async_trait]
impl ChunkSource for CdnChunkSource {
    async fn fetch(&self, manifest: &Manifest, chunk: &ChunkInfo) -> Result<Vec<u8>, StoreError> {
        let rel = chunk_path(manifest.version, chunk);
        let mut last = String::from("no CDN available");
        for base in &self.base_urls {
            let url = format!("{base}/{rel}");
            match self.http.get(&url).timeout(Duration::from_secs(60)).send().await {
                Ok(r) if r.status().is_success() => match r.bytes().await {
                    Ok(b) => return Ok(b.to_vec()),
                    Err(e) => last = e.without_url().to_string(),
                },
                Ok(r) => last = format!("CDN returned {}", r.status()),
                Err(e) => last = e.without_url().to_string(),
            }
        }
        Err(StoreError::Network(last))
    }
}

/// The manifest as a shared install plan; chunk `i` of the plan is `guids[i]`.
fn plan(m: &Manifest) -> (Plan, Vec<Guid>) {
    let mut index: HashMap<Guid, usize> = HashMap::new();
    let mut guids = Vec::new();
    let mut files = Vec::with_capacity(m.files.len());
    for f in &m.files {
        let mut parts = Vec::with_capacity(f.parts.len());
        for p in &f.parts {
            let chunk = *index.entry(p.guid).or_insert_with(|| {
                guids.push(p.guid);
                guids.len() - 1
            });
            parts.push(Part { chunk, offset: p.offset as usize, size: p.size as usize });
        }
        files.push(PlanFile {
            keep: false,
            path: f.path.clone(),
            size: f.size,
            check: FileCheck::whole(HashAlgo::Sha1, f.size, f.sha1.to_vec()),
            parts,
        });
    }
    (Plan { build: m.build_version.clone(), files }, guids)
}

struct EpicFetcher<'a> {
    m: &'a Manifest,
    source: &'a dyn ChunkSource,
    guids: Vec<Guid>,
}

impl EpicFetcher<'_> {
    fn info(&self, chunk: usize) -> Result<&ChunkInfo, StoreError> {
        self.m.chunks.get(&self.guids[chunk]).ok_or_else(|| StoreError::Corrupt("unknown chunk".into()))
    }
}

#[async_trait::async_trait]
impl ChunkFetcher for EpicFetcher<'_> {
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        self.source.fetch(self.m, self.info(chunk)?).await
    }

    fn decode(&self, chunk: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        let info = self.info(chunk)?;
        let data = decode_chunk(&raw)?;
        if info.sha1 != [0u8; 20] {
            let got: [u8; 20] = Sha1::digest(&data).into();
            if got != info.sha1 {
                return Err(StoreError::Corrupt(format!("chunk {} failed its hash check", info.guid.hex())));
            }
        }
        Ok(data)
    }
}

pub async fn install(
    m: &Manifest,
    dir: &Path,
    source: &dyn ChunkSource,
    progress: ProgressSink,
    cancel: CancellationToken,
    env: &EngineEnv<'_>,
) -> Result<InstalledBuild, StoreError> {
    let (plan, guids) = plan(m);
    let fetcher = EpicFetcher { m, source, guids };
    shared::install(&plan, dir, &fetcher, progress, cancel, env).await
}

pub async fn verify(
    m: &Manifest,
    dir: &Path,
    progress: ProgressSink,
    cancel: CancellationToken,
) -> Result<VerifyReport, StoreError> {
    shared::verify(&plan(m).0, dir, progress, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::RateLimiter;
    use crate::epic::manifest::{self, Manifest};
    use crate::epic::testkit::{self, MemChunks};
    use crate::install::journal::forget;
    use crate::install::paths::safe_join;
    use crate::install::DEFAULT_CACHE_CAP;
    use crate::store::{Progress, StoreError};
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    fn files() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("Game.exe", (0..5000u32).map(|i| (i * 7 % 256) as u8).collect()),
            ("Data/level1.pak", vec![3u8; 2500]),
            ("Data/Ünïcødé.txt", b"unicode!".to_vec()),
            ("empty.cfg", vec![]),
        ]
    }

    fn setup(files: &[(&str, Vec<u8>)]) -> (Manifest, MemChunks) {
        let b = testkit::build("1.0", files, "");
        (manifest::parse(&b.manifest).unwrap(), MemChunks::new(b.chunks))
    }

    struct Free(u64);
    impl crate::downloads::disk::FreeSpace for Free {
        fn available(&self, _p: &Path) -> u64 {
            self.0
        }
    }

    async fn install_with(
        m: &Manifest,
        src: &MemChunks,
        dir: &Path,
        cancel: CancellationToken,
        free: u64,
        cache_cap: usize,
    ) -> Result<InstalledBuild, StoreError> {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let limiter = RateLimiter::new(None);
        let free = Free(free);
        let env = EngineEnv { limiter: &limiter, free_space: &free, cache_cap };
        install(m, dir, src, tx, cancel, &env).await
    }

    async fn run_install(m: &Manifest, src: &MemChunks, dir: &Path, cancel: CancellationToken) -> Result<InstalledBuild, StoreError> {
        install_with(m, src, dir, cancel, u64::MAX, DEFAULT_CACHE_CAP).await
    }

    #[tokio::test]
    async fn refuses_to_start_when_the_game_does_not_fit_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let (m, src) = setup(&files());
        let r = install_with(&m, &src, tmp.path(), CancellationToken::new(), 100, DEFAULT_CACHE_CAP).await;
        assert_eq!(r.unwrap_err(), StoreError::DiskFull);
        assert!(src.fetched.lock().unwrap().is_empty());
        assert!(!safe_join(tmp.path(), "Game.exe").unwrap().exists());
        assert!(!safe_join(tmp.path(), "Game.exe.wgl-part").unwrap().exists());
    }

    #[tokio::test]
    async fn the_space_check_counts_only_what_is_left_to_download() {
        let tmp = tempfile::tempdir().unwrap();
        let (m, src) = setup(&files());
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        // Everything is already there: no space needed.
        install_with(&m, &src, tmp.path(), CancellationToken::new(), 0, DEFAULT_CACHE_CAP).await.unwrap();
    }

    #[tokio::test]
    async fn cancel_is_honoured_while_checking_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (m, src) = setup(&files());
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        // Force a full re-check of every file, then cancel before it starts.
        forget(tmp.path(), &m.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>()).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(run_install(&m, &src, tmp.path(), cancel).await.unwrap_err(), StoreError::Cancelled);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn update_trusts_unchanged_files_without_reading_them() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let v1 = vec![("keep.bin", vec![1u8; 1500]), ("old.bin", vec![2u8; 100])];
        let (m1, s1) = setup(&v1);
        run_install(&m1, &s1, tmp.path(), CancellationToken::new()).await.unwrap();

        // Hold keep.bin open with no sharing: any attempt to read or replace it fails.
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(tmp.path().join("keep.bin")).unwrap();

        let v2 = vec![("keep.bin", vec![1u8; 1500]), ("new.bin", vec![3u8; 100])];
        let b2 = testkit::build("2.0", &v2, "");
        let m2 = manifest::parse(&b2.manifest).unwrap();
        let s2 = MemChunks::new(b2.chunks);
        run_install(&m2, &s2, tmp.path(), CancellationToken::new()).await.unwrap();
        let keep_chunks: Vec<_> = m2.files[0].parts.iter().map(|p| p.guid).collect();
        assert!(keep_chunks.iter().all(|g| !s2.fetched.lock().unwrap().contains(g)));
    }

    #[tokio::test]
    async fn chunks_shared_by_distant_files_survive_a_tiny_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: Vec<u8> = (0..2500u32).map(|i| (i % 199) as u8).collect();
        let f = vec![("a.bin", shared.clone()), ("b.bin", vec![4u8; 1500]), ("c.bin", shared.clone())];
        let (mut m, src) = setup(&f);
        // c.bin reuses a.bin's chunks, as Epic's deduplication does.
        m.files[2].parts = m.files[0].parts.clone();
        install_with(&m, &src, tmp.path(), CancellationToken::new(), u64::MAX, 0).await.unwrap();
        assert_eq!(std::fs::read(tmp.path().join("c.bin")).unwrap(), shared);
        assert!(run_verify(&m, tmp.path()).await.ok);
        // With no room to keep it, the shared chunk was downloaded again when c.bin needed it.
        let first = m.files[0].parts[0].guid;
        assert_eq!(src.fetched.lock().unwrap().iter().filter(|g| **g == first).count(), 2);
    }

    async fn run_verify(m: &Manifest, dir: &Path) -> VerifyReport {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        verify(m, dir, tx, CancellationToken::new()).await.unwrap()
    }

    fn read(dir: &Path, rel: &str) -> Vec<u8> {
        std::fs::read(safe_join(dir, rel).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn installs_every_file_with_matching_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let f = files();
        let (m, src) = setup(&f);
        let built = run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        assert_eq!(built.build, "1.0");
        assert_eq!(built.size, 5000 + 2500 + 8);
        for (p, data) in &f {
            assert_eq!(&read(tmp.path(), p), data, "{p}");
        }
        assert!(run_verify(&m, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn installs_into_paths_with_brackets_unicode_and_over_260_chars() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("WGL [Windows Game Launcher]").join("Ünïcødé game");
        let deep = format!("{}/{}/file.bin", "a".repeat(120), "b".repeat(120));
        let f = vec![(deep.as_str(), vec![9u8; 1500])];
        let (m, src) = setup(&f);
        run_install(&m, &src, &dir, CancellationToken::new()).await.unwrap();
        let full = safe_join(&dir, &deep).unwrap();
        assert!(full.to_string_lossy().len() > 260);
        assert_eq!(std::fs::read(&full).unwrap(), vec![9u8; 1500]);
    }

    #[tokio::test]
    async fn resume_skips_files_already_finished() {
        let tmp = tempfile::tempdir().unwrap();
        let f = files();
        let (m, src) = setup(&f);
        // First run: cancel as soon as the first file is done.
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::watch::channel(Progress::default());
        let c2 = cancel.clone();
        let watcher = tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                if rx.borrow().bytes_done >= 5000 {
                    c2.cancel();
                }
            }
        });
        let limiter = RateLimiter::new(None);
        let free = Free(u64::MAX);
        let env = EngineEnv { limiter: &limiter, free_space: &free, cache_cap: DEFAULT_CACHE_CAP };
        let r = install(&m, tmp.path(), &src, tx, cancel, &env).await;
        let _ = watcher.await;
        assert_eq!(r.unwrap_err(), StoreError::Cancelled);
        // A leftover partial file must be redone, never counted.
        std::fs::write(safe_join(tmp.path(), "Data/level1.pak.wgl-part").unwrap(), b"junk").ok();

        let first_file_chunks: Vec<_> = m.files[0].parts.iter().map(|p| p.guid).collect();
        src.fetched.lock().unwrap().clear();
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        let fetched = src.fetched.lock().unwrap().clone();
        assert!(first_file_chunks.iter().all(|g| !fetched.contains(g)), "first file was downloaded again");
        assert!(run_verify(&m, tmp.path()).await.ok);
        assert!(!safe_join(tmp.path(), "Data/level1.pak.wgl-part").unwrap().exists());
    }

    #[tokio::test]
    async fn a_manifest_with_an_escaping_path_writes_nothing_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("game");
        let f = vec![("ok.txt", b"fine".to_vec()), ("../evil.dll", b"bad".to_vec())];
        let (m, src) = setup(&f);
        let r = run_install(&m, &src, &dir, CancellationToken::new()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))));
        assert!(!tmp.path().join("evil.dll").exists());
    }

    #[tokio::test]
    async fn verify_finds_a_damaged_file_and_repair_fixes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let f = files();
        let (m, src) = setup(&f);
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        std::fs::write(safe_join(tmp.path(), "Data/level1.pak").unwrap(), b"broken").unwrap();
        let report = run_verify(&m, tmp.path()).await;
        assert!(!report.ok);
        assert_eq!(report.bad_files, vec!["Data/level1.pak"]);
        forget(tmp.path(), &report.bad_files).unwrap();
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        assert!(run_verify(&m, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_chunk_with_a_bad_hash_is_corrupt_and_not_journaled() {
        let tmp = tempfile::tempdir().unwrap();
        let f = vec![("a.bin", vec![1u8; 100])];
        let (m, src) = setup(&f);
        *src.corrupt.lock().unwrap() = Some(m.files[0].parts[0].guid);
        let r = run_install(&m, &src, tmp.path(), CancellationToken::new()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))));
        assert!(!safe_join(tmp.path(), "a.bin").unwrap().exists());
        *src.corrupt.lock().unwrap() = None;
        run_install(&m, &src, tmp.path(), CancellationToken::new()).await.unwrap();
        assert!(run_verify(&m, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn update_keeps_unchanged_files_and_removes_dropped_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let v1 = vec![("keep.bin", vec![1u8; 1500]), ("old.bin", vec![2u8; 100])];
        let (m1, s1) = setup(&v1);
        run_install(&m1, &s1, tmp.path(), CancellationToken::new()).await.unwrap();

        let v2 = vec![("keep.bin", vec![1u8; 1500]), ("new.bin", vec![3u8; 100])];
        let b2 = testkit::build("2.0", &v2, "");
        let m2 = manifest::parse(&b2.manifest).unwrap();
        let s2 = MemChunks::new(b2.chunks);
        let built = run_install(&m2, &s2, tmp.path(), CancellationToken::new()).await.unwrap();
        assert_eq!(built.build, "2.0");
        let keep_chunks: Vec<_> = m2.files[0].parts.iter().map(|p| p.guid).collect();
        assert!(keep_chunks.iter().all(|g| !s2.fetched.lock().unwrap().contains(g)));
        assert!(!tmp.path().join("old.bin").exists());
        assert_eq!(std::fs::read(tmp.path().join("new.bin")).unwrap(), vec![3u8; 100]);
    }
}
