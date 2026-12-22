//! For stores that hand out plain files: fetches them in pieces (so pausing, resuming and the speed
//! limit work as everywhere else), and unpacks a game that comes as one archive.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::engine::{self, ChunkFetcher, FileCheck, HashAlgo, Part, Plan, PlanFile};
use super::paths::{long_path, safe_join};
use super::{io_err, EngineEnv};
use crate::store::{InstalledBuild, ProgressSink, StoreError, VerifyReport};

/// How much is asked for at a time.
pub const PIECE: u64 = 8 << 20;
/// A single file is kept in volumes this big while it downloads, so a pause loses little.
const VOLUME_PIECES: usize = 2;
/// How long a server may send nothing.
const QUIET: Duration = Duration::from_secs(30);
/// The archive waits here until it is unpacked.
pub const WORK: &str = ".wgl-download";
/// What was unpacked, for checking later.
pub const LIST: &str = ".wgl-files.json";

/// Where a numbered file can be downloaded right now. `again`: the last address didn't work.
#[async_trait::async_trait]
pub trait Addresses: Send + Sync {
    async fn address(&self, file: usize, again: bool) -> Result<String, StoreError>;
}

/// A piece of one file.
struct Slice {
    file: usize,
    from: u64,
    len: u64,
    of: u64,
}

/// Downloads whole files as numbered pieces.
pub struct Pieces<'a> {
    http: &'a reqwest::Client,
    from: &'a dyn Addresses,
    slices: Vec<Slice>,
}

/// Plans to fetch `files` (path, size, check), numbered in order.
pub fn pieces<'a>(http: &'a reqwest::Client, from: &'a dyn Addresses, build: &str, files: Vec<(String, u64, FileCheck)>) -> (Plan, Pieces<'a>) {
    let mut slices = Vec::new();
    let files = files
        .into_iter()
        .enumerate()
        .map(|(file, (path, size, check))| {
            let parts = (0..size.div_ceil(PIECE))
                .map(|n| {
                    let len = PIECE.min(size - n * PIECE);
                    slices.push(Slice { file, from: n * PIECE, len, of: size });
                    Part { chunk: slices.len() - 1, offset: 0, size: len as usize }
                })
                .collect();
            PlanFile { path, size, check, parts, keep: false }
        })
        .collect();
    (Plan { build: build.into(), files }, Pieces { http, from, slices })
}

impl Pieces<'_> {
    async fn try_once(&self, s: &Slice, again: bool) -> Result<Vec<u8>, StoreError> {
        let net = |e: reqwest::Error| StoreError::Network(e.without_url().to_string());
        let url = self.from.address(s.file, again).await?;
        let r = self.http.get(url).header("Range", format!("bytes={}-{}", s.from, s.from + s.len - 1)).send();
        let silent = || StoreError::Network("the download server went quiet".into());
        let mut r = tokio::time::timeout(QUIET, r).await.map_err(|_| silent())?.map_err(net)?;
        let whole = match r.status().as_u16() {
            206 => false,
            // No ranges here. Fine for a small file; a big one would be fetched whole for every piece.
            200 if s.of <= 8 * PIECE => true,
            200 => return Err(StoreError::Other("the download server can't send this file in pieces".into())),
            code => return Err(StoreError::Network(format!("the download server returned {code}"))),
        };
        // Any speed will do, as long as something keeps coming.
        let mut body = Vec::with_capacity(s.len as usize);
        while let Some(some) = tokio::time::timeout(QUIET, r.chunk()).await.map_err(|_| silent())?.map_err(net)? {
            body.extend_from_slice(&some);
        }
        let part = if whole { body.get(s.from as usize..(s.from + s.len) as usize) } else { Some(&body[..]) };
        part.filter(|p| p.len() as u64 == s.len).map(<[u8]>::to_vec).ok_or_else(|| StoreError::Network("the download was cut short".into()))
    }
}

#[async_trait::async_trait]
impl ChunkFetcher for Pieces<'_> {
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        let mut wait = Duration::from_millis(500);
        for attempt in 0..5 {
            match self.try_once(&self.slices[chunk], attempt > 0).await {
                Err(StoreError::Network(e)) if attempt < 4 => tracing::info!(error = %e, "trying a piece again"),
                done => return done,
            }
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        Err(StoreError::Network("the download server didn't answer".into()))
    }

    fn decode(&self, _: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        Ok(raw)
    }
}

#[derive(Serialize, Deserialize)]
struct Unpacked {
    path: String,
    size: u64,
    crc32: u32,
}

/// A file kept in volumes, read as one.
struct Volumes {
    files: Vec<(File, u64)>,
    at: u64,
}

impl Volumes {
    fn open(paths: impl Iterator<Item = PathBuf>) -> std::io::Result<Volumes> {
        let files = paths.map(|p| File::open(long_path(p)).and_then(|f| f.metadata().map(|m| m.len()).map(|len| (f, len)))).collect::<Result<_, _>>()?;
        Ok(Volumes { files, at: 0 })
    }
}

impl Read for Volumes {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut start = 0;
        for (f, len) in &mut self.files {
            if self.at < start + *len {
                f.seek(SeekFrom::Start(self.at - start))?;
                let n = f.read(buf)?;
                self.at += n as u64;
                return Ok(n);
            }
            start += *len;
        }
        Ok(0)
    }
}

impl Seek for Volumes {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let len: u64 = self.files.iter().map(|(_, len)| len).sum();
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => len.checked_add_signed(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
        };
        self.at = at.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        Ok(self.at)
    }
}

/// Copies to the end, stopping when cancelled.
fn copy(from: &mut dyn Read, to: &Path, cancel: &CancellationToken) -> Result<(), StoreError> {
    let mut out = File::create(to).map_err(io_err)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        // What can't be read is a damaged archive; what can't be written is the disk.
        let n = from.read(&mut buf).map_err(|e| StoreError::Corrupt(format!("the game's archive: {e}")))?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&buf[..n]).map_err(io_err)?;
    }
}

const ODD_ZIP: &str = "an unusual kind of .zip file";

fn blocked(what: &str) -> StoreError {
    StoreError::Other(format!("This game comes as {what}, which WGL can't unpack. Download it from the store's site, install it, then use Add a game in the Library."))
}

/// Fetches the one file a game comes as and unpacks it into `dir` (or keeps it, if it is the game).
#[allow(clippy::too_many_arguments)]
pub async fn install(
    http: &reqwest::Client,
    from: &dyn Addresses,
    name: &str,
    size: u64,
    build: &str,
    dir: &Path,
    progress: ProgressSink,
    cancel: CancellationToken,
    env: &EngineEnv<'_>,
) -> Result<InstalledBuild, StoreError> {
    let lower = name.to_lowercase();
    let is_zip = lower.ends_with(".zip");
    if lower.ends_with(".msi") || (lower.ends_with(".exe") && ["setup", "install"].iter().any(|w| lower.contains(w))) {
        return Err(blocked("an installer"));
    }
    if !is_zip && !lower.ends_with(".exe") {
        return Err(blocked(&format!("a .{} file", lower.rsplit('.').next().unwrap_or("?"))));
    }
    // These stores give no checksum; an archive carries its own.
    let check = FileCheck::whole(HashAlgo::SizeOnly, size, Vec::new());
    let work = dir.join(WORK);
    let kept = if is_zip { "archive.zip".to_string() } else { crate::commands::sanitize_folder_name(name) };
    let (mut plan, pieces) = pieces(http, from, build, vec![(kept.clone(), size, check)]);
    let parts = plan.files.remove(0).parts;
    plan.files = parts
        .chunks(VOLUME_PIECES)
        .enumerate()
        .map(|(n, parts)| {
            let size = parts.iter().map(|p| p.size as u64).sum();
            PlanFile { path: format!("{n:05}"), size, check: FileCheck::whole(HashAlgo::SizeOnly, size, Vec::new()), parts: parts.to_vec(), keep: false }
        })
        .collect();
    // Volumes of another build look the same from outside, so they can't be used.
    if work.exists() && super::journal::load_journal(&work).build != build {
        std::fs::remove_dir_all(long_path(work.clone())).map_err(io_err)?;
    }
    engine::install(&plan, &work, &pieces, progress, cancel.clone(), env).await?;
    let volumes: Vec<PathBuf> = plan.files.iter().map(|f| work.join(&f.path)).collect();

    let (dir, build) = (dir.to_path_buf(), build.to_string());
    tokio::task::spawn_blocking(move || {
        let before = read_list(&dir).unwrap_or_default();
        let whole = Volumes::open(volumes.into_iter()).map_err(io_err)?;
        let files = match if is_zip { unpack(whole, &dir, &cancel) } else { keep(whole, &dir, &kept, &cancel) } {
            // Nothing to gain from the same archive again: the next try starts over.
            Err(e) if matches!(e, StoreError::Corrupt(_)) || e == blocked(ODD_ZIP) => {
                let _ = std::fs::remove_dir_all(long_path(work));
                return Err(e);
            }
            done => done?,
        };
        remove_old(&dir, &before, &files);
        std::fs::write(long_path(dir.join(LIST)), serde_json::to_vec(&files).map_err(|e| StoreError::Other(e.to_string()))?).map_err(io_err)?;
        std::fs::remove_dir_all(long_path(work)).map_err(io_err)?;
        Ok(InstalledBuild { build, size: files.iter().map(|f| f.size).sum() })
    })
    .await
    .map_err(|e| StoreError::Other(e.to_string()))?
}

fn keep(mut whole: Volumes, dir: &Path, name: &str, cancel: &CancellationToken) -> Result<Vec<Unpacked>, StoreError> {
    let target = dir.join(name);
    copy(&mut whole, &long_path(target.clone()), cancel)?;
    let (size, crc32) = measure(&target).map_err(io_err)?;
    Ok(vec![Unpacked { path: name.into(), size, crc32 }])
}

fn unpack(whole: Volumes, dir: &Path, cancel: &CancellationToken) -> Result<Vec<Unpacked>, StoreError> {
    let bad = |e: zip::result::ZipError| StoreError::Corrupt(format!("the game's archive: {e}"));
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(whole)).map_err(bad)?;
    // Everything is checked before anything is written.
    let targets: Vec<Option<PathBuf>> = (0..zip.len())
        .map(|i| {
            let f = zip.by_index_raw(i).map_err(bad)?;
            if f.encrypted() || !matches!(f.compression(), zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated) {
                return Err(blocked(ODD_ZIP));
            }
            if f.is_dir() { Ok(None) } else { safe_join(dir, &f.name().replace('\\', "/")).map(Some) }
        })
        .collect::<Result<_, StoreError>>()?;
    let mut files = Vec::new();
    for (i, target) in targets.into_iter().enumerate() {
        let Some(target) = target.map(long_path) else { continue };
        let mut f = zip.by_index(i).map_err(bad)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        // Reading to the end also checks the file's CRC-32.
        copy(&mut f, &target, cancel)?;
        files.push(Unpacked { path: f.name().replace('\\', "/"), size: f.size(), crc32: f.crc32() });
    }
    Ok(files)
}

/// Deletes what the last version had and this one doesn't, unless it has changed since: that may
/// be a save.
fn remove_old(dir: &Path, before: &[Unpacked], now: &[Unpacked]) {
    let now: std::collections::HashSet<String> = now.iter().map(|f| f.path.to_lowercase()).collect();
    for f in before.iter().filter(|f| !now.contains(&f.path.to_lowercase())) {
        if let Some(p) = safe_join(dir, &f.path).ok().filter(|p| is_as_unpacked(p, f)) {
            let _ = std::fs::remove_file(long_path(p));
        }
    }
}

fn is_as_unpacked(path: &Path, f: &Unpacked) -> bool {
    measure(path).is_ok_and(|m| m == (f.size, f.crc32))
}

fn read_list(dir: &Path) -> Option<Vec<Unpacked>> {
    serde_json::from_slice(&std::fs::read(long_path(dir.join(LIST))).ok()?).ok()
}

fn measure(path: &Path) -> std::io::Result<(u64, u32)> {
    let mut f = File::open(long_path(path.to_path_buf()))?;
    let mut crc = flate2::Crc::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok((size, crc.sum()));
        }
        crc.update(&buf[..n]);
        size += n as u64;
    }
}

/// Checks the files against what was unpacked. Repairing means installing again.
pub fn verify(dir: &Path) -> Result<VerifyReport, StoreError> {
    // Without the list nothing can be vouched for.
    let Some(files) = read_list(dir) else { return Ok(VerifyReport { ok: false, bad_files: vec![LIST.into()] }) };
    let bad = |f: &&Unpacked| !safe_join(dir, &f.path).is_ok_and(|p| is_as_unpacked(&p, f));
    let bad_files: Vec<String> = files.iter().filter(bad).map(|f| f.path.clone()).collect();
    Ok(VerifyReport { ok: bad_files.is_empty(), bad_files })
}

/// The program that is the game: what an itch.io game itself names, else the one called like the
/// game, else the biggest closest to the top.
pub fn find_program(dir: &Path, title: &str) -> Option<PathBuf> {
    if let Ok(toml) = std::fs::read_to_string(dir.join(".itch.toml")) {
        let named = toml.lines().filter_map(|l| l.trim().strip_prefix("path")?.trim_start().strip_prefix('=')).map(|v| v.trim().trim_matches(['"', '\'']));
        if let Some(p) = named.filter(|v| v.to_lowercase().ends_with(".exe")).filter_map(|v| safe_join(dir, v).ok()).find(|p| p.is_file()) {
            return Some(p);
        }
    }
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    let not_the_game = ["unins", "crash", "setup", "install", "redist", "dxsetup", "dotnet", "notification", "update", "vcredist"];
    let title = plain(title);
    let mut found: Vec<(bool, usize, std::cmp::Reverse<u64>, PathBuf)> = Vec::new();
    let mut folders = vec![(dir.to_path_buf(), 0)];
    while let Some((folder, depth)) = folders.pop() {
        for e in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (path, name) = (e.path(), e.file_name().to_string_lossy().to_lowercase());
            if path.is_dir() {
                if depth < 4 {
                    folders.push((path, depth + 1));
                }
            } else if name.ends_with(".exe") && !not_the_game.iter().any(|w| name.contains(w)) {
                let own = plain(name.trim_end_matches(".exe"));
                let named = !own.is_empty() && !title.is_empty() && (title.contains(&own) || own.contains(&title));
                found.push((!named, depth, std::cmp::Reverse(e.metadata().map(|m| m.len()).unwrap_or(0)), path));
            }
        }
    }
    found.sort();
    found.into_iter().next().map(|(_, _, _, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::disk::RealFreeSpace;
    use crate::downloads::RateLimiter;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    /// Serves `body`, by range when `ranges`; the first `broken` requests fail.
    async fn serve(body: Vec<u8>, ranges: bool, broken: usize) -> MockServer {
        let server = MockServer::start().await;
        let asked = AtomicUsize::new(0);
        Mock::given(wiremock::matchers::any())
            .respond_with(move |r: &Request| {
                if asked.fetch_add(1, Ordering::SeqCst) < broken {
                    return ResponseTemplate::new(403);
                }
                let range = r.headers.get("range").and_then(|v| v.to_str().ok()?.strip_prefix("bytes=")?.split_once('-').map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap())));
                match range.filter(|_| ranges) {
                    Some((a, b)) => ResponseTemplate::new(206).set_body_bytes(&body[a..=b.min(body.len() - 1)]),
                    None => ResponseTemplate::new(200).set_body_bytes(body.clone()),
                }
            })
            .mount(&server)
            .await;
        server
    }

    struct Fixed(String, AtomicUsize);

    #[async_trait::async_trait]
    impl Addresses for Fixed {
        async fn address(&self, _: usize, again: bool) -> Result<String, StoreError> {
            self.1.fetch_add(again as usize, Ordering::SeqCst);
            Ok(self.0.clone())
        }
    }

    async fn get(server: &MockServer, name: &str, size: usize, dir: &Path) -> Result<InstalledBuild, StoreError> {
        let limiter = RateLimiter::new(None);
        let env = EngineEnv { limiter: &limiter, free_space: &RealFreeSpace, cache_cap: 1 << 30 };
        let from = Fixed(server.uri(), AtomicUsize::new(0));
        install(&reqwest::Client::new(), &from, name, size as u64, "b1", dir, tokio::sync::watch::channel(Default::default()).0, CancellationToken::new(), &env).await
    }

    #[tokio::test]
    async fn fetches_unpacks_checks_and_tidies_up() {
        let big: Vec<u8> = (0..PIECE as usize + 5000).map(|i| (i * 7 + i / 251) as u8).collect();
        let body = zip_of(&[("Game/game.exe", b"MZ"), ("Game/data.bin", &big)]);
        for ranges in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let server = serve(body.clone(), ranges, 1).await;
            let built = get(&server, "game.zip", body.len(), dir.path()).await.unwrap();
            assert_eq!((built.build.as_str(), built.size), ("b1", big.len() as u64 + 2));
            assert_eq!(std::fs::read(dir.path().join("Game/data.bin")).unwrap(), big);
            assert!(!dir.path().join(WORK).exists(), "the archive is gone");
            assert!(verify(dir.path()).unwrap().ok);
            std::fs::write(dir.path().join("Game/game.exe"), b"XX").unwrap();
            assert_eq!(verify(dir.path()).unwrap().bad_files, ["Game/game.exe"]);
        }
    }

    #[tokio::test]
    async fn an_archive_cant_write_outside_the_games_folder() {
        let body = zip_of(&[("ok.txt", b"1"), ("../evil.txt", b"2")]);
        let outer = tempfile::tempdir().unwrap();
        let dir = outer.path().join("game");
        let server = serve(body.clone(), true, 0).await;
        assert!(get(&server, "a.zip", body.len(), &dir).await.is_err());
        assert!(!outer.path().join("evil.txt").exists());
    }

    #[tokio::test]
    async fn a_lone_program_is_kept_and_other_kinds_are_explained() {
        let dir = tempfile::tempdir().unwrap();
        let server = serve(b"MZ program".to_vec(), true, 0).await;
        get(&server, "My Game.exe", 10, dir.path()).await.unwrap();
        assert!(dir.path().join("My Game.exe").is_file());
        for name in ["game.7z", "game.rar", "Game Setup.exe", "installer-win.exe", "game.msi"] {
            let e = get(&server, name, 10, dir.path()).await.unwrap_err().to_string();
            assert!(e.contains("Add a game"), "{name}: {e}");
        }
    }

    #[test]
    fn finds_the_games_own_program() {
        let dir = tempfile::tempdir().unwrap();
        let put = |p: &str, size: usize| {
            let p = dir.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0; size]).unwrap();
        };
        put("Sky Game/UnityCrashHandler64.exe", 900);
        put("Sky Game/unins000.exe", 800);
        put("Sky Game/redist/vc_redist.x64.exe", 9000);
        put("Sky Game/tools/editor.exe", 5000);
        put("Sky Game/SkyGame.exe", 100);
        put("Sky Game/helper.exe", 200);
        assert_eq!(find_program(dir.path(), "Sky Game").unwrap(), dir.path().join("Sky Game").join("SkyGame.exe"));
        assert_eq!(find_program(dir.path(), "Something else").unwrap(), dir.path().join("Sky Game").join("helper.exe"), "then the biggest near the top");
        std::fs::write(dir.path().join(".itch.toml"), "[[actions]]\nname = \"play\"\npath = \"Sky Game/tools/editor.exe\"\n").unwrap();
        assert_eq!(find_program(dir.path(), "Sky Game").unwrap(), dir.path().join("Sky Game").join("tools").join("editor.exe"), "itch.io games can say");
        assert_eq!(find_program(tempfile::tempdir().unwrap().path(), "x"), None);
    }

    fn stored(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn pausing_keeps_what_was_downloaded() {
        let body = stored(&[("game.exe", &vec![7u8; 3 * PIECE as usize])]);
        let dir = tempfile::tempdir().unwrap();
        // Everything after the first two pieces hangs, so the pause always comes in the middle.
        let server = MockServer::start().await;
        let (all, started) = (body.clone(), std::sync::Arc::new(tokio::sync::Notify::new()));
        let reached = started.clone();
        Mock::given(wiremock::matchers::any())
            .respond_with(move |r: &Request| {
                let from: usize = r.headers["range"].to_str().unwrap()[6..].split('-').next().unwrap().parse().unwrap();
                let piece = PIECE as usize;
                let reply = ResponseTemplate::new(206).set_body_bytes(&all[from..(from + piece).min(all.len())]);
                if from < 2 * piece { reply } else { reached.notify_one(); reply.set_delay(std::time::Duration::from_secs(60)) }
            })
            .mount(&server)
            .await;
        let (cancel, limiter) = (CancellationToken::new(), RateLimiter::new(None));
        let env = EngineEnv { limiter: &limiter, free_space: &RealFreeSpace, cache_cap: 1 << 30 };
        let (tx, mut rx) = tokio::sync::watch::channel(crate::store::Progress::default());
        let stop = cancel.clone();
        tokio::spawn(async move {
            while rx.borrow_and_update().bytes_done < 2 * PIECE && rx.changed().await.is_ok() {}
            stop.cancel();
        });
        let (http, from) = (reqwest::Client::new(), Fixed(server.uri(), AtomicUsize::new(0)));
        let e = install(&http, &from, "g.zip", body.len() as u64, "b1", dir.path(), tx, cancel, &env).await;
        assert_eq!(e, Err(StoreError::Cancelled));

        let again = serve(body.clone(), true, 0).await;
        get(&again, "g.zip", body.len(), dir.path()).await.unwrap();
        let asked: Vec<String> = again.received_requests().await.unwrap().iter().map(|r| r.headers["range"].to_str().unwrap().to_string()).collect();
        assert!(!asked.iter().any(|r| r.starts_with("bytes=0-")), "asked again for {asked:?}");
    }

    #[tokio::test]
    async fn an_update_removes_the_old_versions_files_but_not_changed_ones() {
        let dir = tempfile::tempdir().unwrap();
        for (n, body) in [zip_of(&[("Game-1.0/game.exe", b"MZ1"), ("Game-1.0/save.dat", b"new")]), zip_of(&[("Game-1.1/game.exe", b"MZ2")])].into_iter().enumerate() {
            let server = serve(body.clone(), true, 0).await;
            get(&server, "g.zip", body.len(), dir.path()).await.unwrap();
            if n == 0 {
                std::fs::write(dir.path().join("Game-1.0/save.dat"), b"my progress").unwrap();
            }
        }
        assert!(!dir.path().join("Game-1.0/game.exe").exists());
        assert_eq!(std::fs::read(dir.path().join("Game-1.0/save.dat")).unwrap(), b"my progress");
        assert_eq!(find_program(dir.path(), "Game").unwrap(), dir.path().join("Game-1.1").join("game.exe"));
    }

    #[tokio::test]
    async fn an_archive_wgl_cant_read_is_explained_before_anything_is_written() {
        let mut body = stored(&[("ok.txt", b"1"), ("odd.txt", b"2")]);
        // Marks the second file as BZip2, in its own header and in the list at the end.
        for (sign, at) in [(b"PK\x03\x04", 8), (b"PK\x01\x02", 10)] {
            let second = body.windows(4).enumerate().filter(|(_, w)| w == sign).map(|(i, _)| i).nth(1).unwrap();
            body[second + at] = 12;
        }
        let dir = tempfile::tempdir().unwrap();
        let server = serve(body.clone(), true, 0).await;
        let e = get(&server, "g.zip", body.len(), dir.path()).await.unwrap_err().to_string();
        assert!(e.contains("Add a game"), "{e}");
        assert!(!dir.path().join("ok.txt").exists());
    }

    #[tokio::test]
    async fn trying_again_after_a_damaged_download_fetches_it_again() {
        let good = stored(&[("game.exe", b"MZ and some more")]);
        let mut damaged = good.clone();
        let at = damaged.windows(4).position(|w| w == b"some").unwrap();
        damaged[at] ^= 1;
        let dir = tempfile::tempdir().unwrap();
        let server = serve(damaged, true, 0).await;
        assert!(matches!(get(&server, "g.zip", good.len(), dir.path()).await, Err(StoreError::Corrupt(_))));
        let server = serve(good.clone(), true, 0).await;
        get(&server, "g.zip", good.len(), dir.path()).await.unwrap();
    }

    #[test]
    fn a_game_whose_list_is_gone_needs_repair() {
        assert!(!verify(tempfile::tempdir().unwrap().path()).unwrap().ok);
    }
}
