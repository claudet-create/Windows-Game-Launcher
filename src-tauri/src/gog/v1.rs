//! GOG generation 1 (older games): a product manifest (root `product`) lists depots; each depot
//! manifest lists files stored as byte ranges of one `main.bin` per product, each with a
//! whole-file MD5. Files go through the shared install engine: a file is one or more byte ranges
//! of `main.bin` (pieces of at most [`RANGE_PIECE`]) checked against the file's MD5.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::builds::text;
use super::engine::{endpoint_url, CdnChunkSource, CdnRequest, Endpoint};
use crate::install::engine::{self as shared, ChunkFetcher, FileCheck, HashAlgo, Part, Plan, PlanFile};
use crate::install::EngineEnv;
use crate::store::{InstalledBuild, ProgressSink, StoreError, VerifyReport};

/// Largest byte range asked for at once (a big file is fetched in pieces this size).
pub const RANGE_PIECE: u64 = 8 << 20;

/// MD5 of no bytes: the check for an empty file.
const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// The URL of a depot manifest: `manifest_url` (the product manifest's) with its last path
/// segment replaced by `name`; any query is kept.
pub fn sibling_url(manifest_url: &str, name: &str) -> String {
    let (head, query) = manifest_url.split_at(manifest_url.find('?').unwrap_or(manifest_url.len()));
    let dir = match head.rfind('/') {
        Some(i) => &head[..=i],
        None => "",
    };
    format!("{dir}{}{query}", urlencoding::encode(name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1Depot {
    pub game_ids: Vec<String>,
    pub languages: Vec<String>,
    pub os_bitness: Vec<String>,
    /// The depot manifest's file name.
    pub manifest: String,
    pub size: u64,
}

/// A product manifest (`repository.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1Manifest {
    /// The base game (`rootGameID`).
    pub product: String,
    /// The build's folder on the CDN (`/windows/<timestamp>/`).
    pub timestamp: String,
    pub install_directory: String,
    pub depots: Vec<V1Depot>,
    /// Redistributables (listed as prerequisites).
    pub redist: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1File {
    /// Relative path with `/` separators.
    pub path: String,
    pub offset: u64,
    pub size: u64,
    /// Whole-file MD5 (hex).
    pub hash: String,
    /// The product whose `main.bin` holds the file.
    pub product: String,
    /// An installer support file (not installed).
    pub support: bool,
}

fn corrupt(what: &str) -> StoreError {
    StoreError::Corrupt(format!("GOG {what} is missing required fields"))
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| text(Some(x))).collect()).unwrap_or_default()
}

/// A number GOG may send as a number or as text.
fn number(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Reads a product manifest.
pub fn parse_v1(v: &Value) -> Result<V1Manifest, StoreError> {
    let p = v.get("product").ok_or_else(|| corrupt("product manifest"))?;
    let timestamp = text(p.get("timestamp")).filter(|t| !t.is_empty()).ok_or_else(|| corrupt("product manifest"))?;
    let entries = p.get("depots").and_then(Value::as_array).ok_or_else(|| corrupt("product manifest"))?;
    let mut depots = Vec::new();
    let mut redist: Vec<String> = Vec::new();
    for d in entries {
        if let Some(name) = d.get("redist").and_then(Value::as_str) {
            if !redist.iter().any(|r| r == name) {
                redist.push(name.to_string());
            }
            continue;
        }
        let Some(manifest) = d.get("manifest").and_then(Value::as_str).filter(|m| !m.is_empty()) else {
            continue;
        };
        depots.push(V1Depot {
            game_ids: strings(d.get("gameIDs")),
            languages: strings(d.get("languages")),
            os_bitness: strings(d.get("osBitness")),
            manifest: manifest.to_string(),
            size: number(d.get("size")).unwrap_or(0),
        });
    }
    Ok(V1Manifest {
        product: text(p.get("rootGameID")).unwrap_or_default(),
        timestamp,
        install_directory: p.get("installDirectory").and_then(Value::as_str).unwrap_or("").to_string(),
        depots,
        redist,
    })
}

/// Reads a depot manifest's files (directories skipped). `product` is the depot's first game id,
/// used when a file doesn't name its own `main.bin`.
pub fn parse_v1_depot(v: &Value, product: &str) -> Result<Vec<V1File>, StoreError> {
    let items = v
        .get("depot")
        .and_then(|d| d.get("files"))
        .and_then(Value::as_array)
        .ok_or_else(|| corrupt("depot manifest"))?;
    let mut files = Vec::new();
    for item in items {
        if item.get("directory").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let path = item.get("path").and_then(Value::as_str).ok_or_else(|| corrupt("depot manifest"))?;
        let path = path.replace('\\', "/").trim_start_matches('/').to_string();
        let size = number(item.get("size")).ok_or_else(|| corrupt("depot manifest"))?;
        let support = item.get("support").and_then(Value::as_bool).unwrap_or(false);
        let url = item.get("url").and_then(Value::as_str).filter(|u| !u.is_empty());
        let hash = item.get("hash").and_then(Value::as_str).filter(|h| !h.is_empty()).map(str::to_lowercase);
        if size == 0 {
            // GOG lists empty files as just `{path, size: 0}`: nothing to fetch, nothing to look up.
            files.push(V1File { path, offset: 0, size: 0, hash: EMPTY_MD5.into(), product: product.to_string(), support });
            continue;
        }
        // A file with data needs to say where it is in which main.bin, and what it hashes to.
        let missing = |what: &str| StoreError::Corrupt(format!("GOG lists {path} without its {what}"));
        let offset = number(item.get("offset")).ok_or_else(|| missing("place in main.bin"))?;
        let url = url.ok_or_else(|| missing("main.bin"))?;
        let hash = hash.ok_or_else(|| missing("checksum"))?;
        // `url` is `<product>/main.bin`, relative to the secure-link root.
        let owner = url
            .split('/')
            .next()
            .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(product);
        files.push(V1File { path, offset, size, hash, product: owner.to_string(), support });
    }
    Ok(files)
}

/// `en-US` → also `en` and `English`; `Neutral` and `*` are every language.
fn language_ok(langs: &[String], lang: &str) -> bool {
    let primary = lang.split('-').next().unwrap_or(lang);
    let name = if primary.eq_ignore_ascii_case("en") { "English" } else { "" };
    langs.is_empty()
        || langs.iter().any(|l| {
            l == "*"
                || l.eq_ignore_ascii_case("Neutral")
                || l.eq_ignore_ascii_case(lang)
                || l.eq_ignore_ascii_case(primary)
                || (!name.is_empty() && l.eq_ignore_ascii_case(name))
        })
}

/// Depots to install: base game and owned DLC, English or language-neutral, 64-bit.
pub fn select_depots(m: &V1Manifest, owned: &HashSet<String>, lang: &str) -> Vec<V1Depot> {
    m.depots
        .iter()
        .filter(|d| {
            let product_ok = d.game_ids.is_empty() || d.game_ids.iter().any(|g| *g == m.product || owned.contains(g));
            let bitness_ok = d.os_bitness.is_empty() || d.os_bitness.iter().any(|b| b == "64");
            product_ok && bitness_ok && language_ok(&d.languages, lang)
        })
        .cloned()
        .collect()
}

#[async_trait::async_trait]
pub trait V1RangeSource: Send + Sync {
    /// Bytes `offset..offset+size` of the product's `main.bin`.
    async fn fetch_range(&self, product: &str, offset: u64, size: u64) -> Result<Vec<u8>, StoreError>;
}

/// `main.bin` from the product's `secure_link` endpoints, with `Range: bytes=<o>-<o+size-1>`.
#[async_trait::async_trait]
impl V1RangeSource for CdnChunkSource<'_> {
    async fn fetch_range(&self, product: &str, offset: u64, size: u64) -> Result<Vec<u8>, StoreError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let url = |ep: &Endpoint| endpoint_url(ep, "/main.bin");
        self.fetch_from(product, &CdnRequest { url: &url, range: Some((offset, size)), size }).await
    }
}

/// One byte range of a product's `main.bin`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Range {
    product: String,
    offset: u64,
    size: u64,
}

/// The files as a shared install plan: each file is consecutive ranges of at most `piece` bytes
/// of its `main.bin` (chunk `i` of the plan is `ranges[i]`), checked by its whole-file MD5.
/// Support files are left out; a path listed twice uses the later listing.
fn plan(files: &[V1File], build_id: &str, piece: u64) -> Result<(Plan, Vec<Range>), StoreError> {
    let mut by_path: HashMap<String, usize> = HashMap::new();
    let mut chosen: Vec<&V1File> = Vec::new();
    for f in files.iter().filter(|f| !f.support) {
        match by_path.get(&f.path.to_lowercase()) {
            Some(&i) => chosen[i] = f,
            None => {
                by_path.insert(f.path.to_lowercase(), chosen.len());
                chosen.push(f);
            }
        }
    }
    let mut index: HashMap<Range, usize> = HashMap::new();
    let mut ranges: Vec<Range> = Vec::new();
    let mut out = Vec::with_capacity(chosen.len());
    for f in chosen {
        let digest = hex::decode(&f.hash)
            .ok()
            .filter(|d| d.len() == 16)
            .ok_or_else(|| StoreError::Corrupt(format!("{} has a bad checksum in its manifest", f.path)))?;
        let end = f
            .offset
            .checked_add(f.size)
            .ok_or_else(|| StoreError::Corrupt(format!("{} points past the end of main.bin", f.path)))?;
        let mut parts = Vec::new();
        let mut at = f.offset;
        while at < end {
            let size = piece.min(end - at);
            let r = Range { product: f.product.clone(), offset: at, size };
            let chunk = *index.entry(r.clone()).or_insert_with(|| {
                ranges.push(r);
                ranges.len() - 1
            });
            parts.push(Part { chunk, offset: 0, size: size as usize });
            at += size;
        }
        out.push(PlanFile { path: f.path.clone(), size: f.size, check: FileCheck::whole(HashAlgo::Md5, f.size, digest), parts, keep: false });
    }
    Ok((Plan { build: build_id.to_string(), files: out }, ranges))
}

struct RangeFetcher<'a> {
    source: &'a dyn V1RangeSource,
    ranges: Vec<Range>,
}

#[async_trait::async_trait]
impl ChunkFetcher for RangeFetcher<'_> {
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        let r = &self.ranges[chunk];
        self.source.fetch_range(&r.product, r.offset, r.size).await
    }

    /// A range is checked by its file's MD5; here only its length.
    fn decode(&self, chunk: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        if raw.len() as u64 != self.ranges[chunk].size {
            return Err(StoreError::Corrupt("GOG sent the wrong amount of data for part of main.bin".into()));
        }
        Ok(raw)
    }
}

pub async fn install_v1(
    files: &[V1File],
    build_id: &str,
    dir: &Path,
    source: &dyn V1RangeSource,
    progress: ProgressSink,
    cancel: CancellationToken,
    env: &EngineEnv<'_>,
) -> Result<InstalledBuild, StoreError> {
    let (plan, ranges) = plan(files, build_id, RANGE_PIECE)?;
    shared::install(&plan, dir, &RangeFetcher { source, ranges }, progress, cancel, env).await
}

pub async fn verify_v1(
    files: &[V1File],
    dir: &Path,
    progress: ProgressSink,
    cancel: CancellationToken,
) -> Result<VerifyReport, StoreError> {
    shared::verify(&plan(files, "", RANGE_PIECE)?.0, dir, progress, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::RateLimiter;
    use crate::gog::testkit::{self, MemRanges, V1Build};
    use crate::install::journal::{forget, load_journal};
    use crate::install::paths::safe_join;
    use crate::install::DEFAULT_CACHE_CAP;
    use crate::store::Progress;
    use serde_json::json;
    use std::time::Duration;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct Free(u64);
    impl crate::downloads::disk::FreeSpace for Free {
        fn available(&self, _p: &Path) -> u64 {
            self.0
        }
    }

    fn files() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("Game.exe", (0..5000u32).map(|i| (i * 7 % 256) as u8).collect()),
            ("Data/level1.pak", vec![3u8; 900]),
            ("Data/Ünïcødé.txt", b"unicode!".to_vec()),
            ("empty.cfg", vec![]),
            ("support/icon.ico", b"support file".to_vec()),
        ]
    }

    /// A one-depot build of product 100 and its files as the store reads them.
    fn setup(f: &[(&str, Vec<u8>)]) -> (V1Build, Vec<V1File>) {
        let mut b = V1Build::default();
        b.depot("100", "d1.json", f, &["support/icon.ico"]);
        let list = parse_v1_depot(&serde_json::from_slice(&b.depots["d1.json"]).unwrap(), "100").unwrap();
        (b, list)
    }

    async fn run_install(files: &[V1File], src: &dyn V1RangeSource, dir: &Path) -> Result<InstalledBuild, StoreError> {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let limiter = RateLimiter::new(None);
        let free = Free(u64::MAX);
        let env = EngineEnv { limiter: &limiter, free_space: &free, cache_cap: DEFAULT_CACHE_CAP };
        install_v1(files, "8001", dir, src, tx, CancellationToken::new(), &env).await
    }

    async fn run_verify(files: &[V1File], dir: &Path) -> VerifyReport {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        verify_v1(files, dir, tx, CancellationToken::new()).await.unwrap()
    }

    #[test]
    fn the_product_manifest_is_read() {
        let bytes = testkit::v1_product_manifest(
            "100",
            37794096,
            vec![
                testkit::v1_depot_ref(&["100"], &["Neutral"], "d1.json", 10),
                testkit::v1_depot_ref(&["200"], &["English"], "d2.json", 20),
                json!({"redist": "DirectX", "executable": {"path": "__redist/DirectX/DXSETUP.exe"}}),
            ],
        );
        let m = parse_v1(&serde_json::from_slice(&bytes).unwrap()).unwrap();
        assert_eq!(m.product, "100");
        assert_eq!(m.timestamp, "37794096");
        assert_eq!(m.install_directory, "Test Game");
        assert_eq!(m.depots.len(), 2);
        assert_eq!(m.depots[0].manifest, "d1.json");
        assert_eq!(m.depots[1].game_ids, vec!["200"]);
        assert_eq!(m.depots[1].size, 20, "sizes arrive as text");
        assert_eq!(m.redist, vec!["DirectX"]);
        assert!(matches!(parse_v1(&json!({"version": 1})), Err(StoreError::Corrupt(_))));
        assert!(matches!(parse_v1(&json!({"product": {"depots": []}})), Err(StoreError::Corrupt(_))), "no timestamp");
    }

    #[test]
    fn a_depot_manifest_is_read_with_offsets_hashes_and_support_flags() {
        let (_b, list) = setup(&files());
        assert_eq!(list.len(), 5, "directories are skipped");
        assert_eq!(list[0].path, "Game.exe", "the leading slash is dropped");
        assert_eq!(list[0].size, 5000);
        assert_eq!(list[0].hash, testkit::md5_hex(&files()[0].1));
        assert_eq!(list[0].product, "100");
        assert_eq!(list[1].path, "Data/level1.pak");
        assert!(list[1].offset > list[0].offset + 5000, "files sit apart in main.bin");
        assert!(list[4].support && !list[0].support);
        assert_eq!(list[4].path, "100/support/icon.ico", "support files carry the product id");
        assert_eq!((list[3].path.as_str(), list[3].size, list[3].hash.as_str()), ("empty.cfg", 0, EMPTY_MD5));
        // A file may name another product's main.bin; numbers may arrive as text.
        let v = json!({"depot": {"files": [
            {"path": "/dlc.pak", "url": "200/main.bin", "offset": "7", "size": "3", "hash": "ABCDEF"},
            {"path": "/Dir", "directory": true}
        ]}});
        let f = parse_v1_depot(&v, "100").unwrap();
        assert_eq!(f, vec![V1File { path: "dlc.pak".into(), offset: 7, size: 3, hash: "abcdef".into(), product: "200".into(), support: false }]);
        assert!(matches!(parse_v1_depot(&json!({"depot": {}}), "100"), Err(StoreError::Corrupt(_))));
        assert!(matches!(parse_v1_depot(&json!({"depot": {"files": [{"path": "/a", "size": 3}]}}), "100"), Err(StoreError::Corrupt(_))), "no offset");
    }

    #[test]
    fn real_zero_size_entries_need_no_url_hash_or_offset_but_files_with_data_do() {
        // As in GOG's real depot manifests.
        let v = json!({"version": 1, "depot": {"name": "Outlast", "files": [
            {"path": "/OLGame/CookedPCConsole/AkCopyStreamFiles.log", "size": 0}
        ]}});
        let f = parse_v1_depot(&v, "1207660064").unwrap();
        assert_eq!(
            f,
            vec![V1File {
                path: "OLGame/CookedPCConsole/AkCopyStreamFiles.log".into(),
                offset: 0,
                size: 0,
                hash: EMPTY_MD5.into(),
                product: "1207660064".into(),
                support: false
            }]
        );
        let entry = |drop: &str| {
            let mut e = json!({"path": "/OLGame/a.txt", "url": "1/main.bin", "size": 350, "hash": "e8af0000000000000000000000000000", "offset": 9});
            e.as_object_mut().unwrap().remove(drop);
            json!({"depot": {"files": [e]}})
        };
        for drop in ["hash", "url", "offset"] {
            match parse_v1_depot(&entry(drop), "1") {
                Err(StoreError::Corrupt(msg)) => assert!(msg.contains("OLGame/a.txt"), "{drop}: {msg}"),
                other => panic!("{drop}: expected Corrupt, got {other:?}"),
            }
        }
    }

    #[test]
    fn depot_manifests_sit_next_to_the_product_manifest() {
        assert_eq!(
            sibling_url("https://cdn.gog.com/content-system/v1/manifests/1/windows/40474204/repository.json?t=x", "2186a8b1.json"),
            "https://cdn.gog.com/content-system/v1/manifests/1/windows/40474204/2186a8b1.json?t=x"
        );
        assert_eq!(sibling_url("https://c/a/b/repository.json", "d.json"), "https://c/a/b/d.json");
    }

    #[tokio::test]
    async fn real_shaped_files_install_at_the_root_and_empty_entries_become_empty_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = V1Build::default();
        b.depot(
            "1207660064",
            "base.json",
            &[
                ("OLGame/Config/a.ini", b"[a]".to_vec()),
                ("OLGame/CookedPCConsole/AkCopyStreamFiles.log", vec![]),
                ("galaxy_test.exe", b"setup".to_vec()),
            ],
            &["galaxy_test.exe"],
        );
        let raw: Value = serde_json::from_slice(&b.depots["base.json"]).unwrap();
        assert_eq!(raw["depot"]["files"][2], json!({"path": "/OLGame/CookedPCConsole/AkCopyStreamFiles.log", "size": 0}));
        let list = parse_v1_depot(&raw, "1207660064").unwrap();
        let src = MemRanges::new(b.bins.clone());
        run_install(&list, &src, tmp.path()).await.unwrap();
        assert_eq!(std::fs::read(tmp.path().join("OLGame").join("Config").join("a.ini")).unwrap(), b"[a]");
        let empty = tmp.path().join("OLGame").join("CookedPCConsole").join("AkCopyStreamFiles.log");
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        assert!(!tmp.path().join("1207660064").exists(), "support files (and their id folder) are skipped");
        assert!(run_verify(&list, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_dlc_file_in_the_base_games_main_bin_is_fetched_from_there() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = V1Build::default();
        b.depot("100", "base.json", &[("Game.exe", vec![1u8; 300])], &[]);
        b.depot("200", "dlc.json", &[("DLC/own.pak", vec![2u8; 40])], &[]);
        b.depot_in("200", "100", "dlc.json", &[("DLC/shared.pak", vec![3u8; 50])], &[]);
        let list = parse_v1_depot(&serde_json::from_slice(&b.depots["dlc.json"]).unwrap(), "200").unwrap();
        assert_eq!(list.iter().map(|f| f.product.as_str()).collect::<Vec<_>>(), vec!["200", "100"]);
        let src = MemRanges::new(b.bins.clone());
        run_install(&list, &src, tmp.path()).await.unwrap();
        assert_eq!(std::fs::read(tmp.path().join("DLC").join("shared.pak")).unwrap(), vec![3u8; 50]);
        assert_eq!(std::fs::read(tmp.path().join("DLC").join("own.pak")).unwrap(), vec![2u8; 40]);
        let products: Vec<_> = src.requests.lock().unwrap().iter().map(|r| r.0.clone()).collect();
        assert!(products.contains(&"100".to_string()) && products.contains(&"200".to_string()), "{products:?}");
    }

    #[test]
    fn select_depots_keeps_base_and_owned_dlc_in_english_or_neutral() {
        let bytes = testkit::v1_product_manifest(
            "100",
            1,
            vec![
                testkit::v1_depot_ref(&["100"], &["Neutral"], "base", 1),
                testkit::v1_depot_ref(&["100"], &["English"], "en", 1),
                testkit::v1_depot_ref(&["100"], &["Deutsch"], "de", 1),
                testkit::v1_depot_ref(&["200"], &["*"], "owned-dlc", 1),
                testkit::v1_depot_ref(&["300"], &["Neutral"], "unowned-dlc", 1),
                json!({"gameIDs": ["100"], "languages": ["en-US"], "osBitness": ["32"], "manifest": "x86", "size": "1"}),
            ],
        );
        let m = parse_v1(&serde_json::from_slice(&bytes).unwrap()).unwrap();
        let owned: HashSet<String> = ["200".to_string()].into();
        let names: Vec<_> = select_depots(&m, &owned, "en-US").into_iter().map(|d| d.manifest).collect();
        assert_eq!(names, vec!["base", "en", "owned-dlc"]);
    }

    #[test]
    fn big_files_are_split_into_range_pieces_and_empty_files_need_no_request() {
        let files = vec![
            V1File { path: "big".into(), offset: 100, size: 2500, hash: testkit::md5_hex(b"x"), product: "100".into(), support: false },
            V1File { path: "empty".into(), offset: 0, size: 0, hash: testkit::md5_hex(b""), product: "100".into(), support: false },
        ];
        let (plan, ranges) = plan(&files, "b", 1000).unwrap();
        let r = |offset, size| Range { product: "100".into(), offset, size };
        assert_eq!(ranges, vec![r(100, 1000), r(1100, 1000), r(2100, 500)]);
        assert_eq!(plan.files.len(), 2);
        assert_eq!(plan.files[0].parts.iter().map(|p| p.chunk).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert!(plan.files[1].parts.is_empty());
        assert_eq!(plan.total_size(), 2500);
        // A file without a usable hash can't be checked, so it's refused.
        let mut bad = files.clone();
        bad[0].hash = "nope".into();
        assert!(matches!(super::plan(&bad, "b", 1000), Err(StoreError::Corrupt(_))));
    }

    #[tokio::test]
    async fn installs_every_file_from_byte_ranges_skips_support_files_and_verifies() {
        let tmp = tempfile::tempdir().unwrap();
        let f = files();
        let (b, list) = setup(&f);
        let src = MemRanges::new(b.bins.clone());
        let built = run_install(&list, &src, tmp.path()).await.unwrap();
        assert_eq!(built.build, "8001");
        assert_eq!(built.size, 5000 + 900 + 8);
        for (p, data) in &f[..4] {
            assert_eq!(&std::fs::read(safe_join(tmp.path(), p).unwrap()).unwrap(), data, "{p}");
        }
        assert!(!tmp.path().join("support").exists(), "support files are not installed");
        assert!(run_verify(&list, tmp.path()).await.ok);
        assert_eq!(load_journal(tmp.path()).hashes["Game.exe"], testkit::md5_hex(&f[0].1));
        // One range per (small) file, none for the empty one or the support file.
        let mut asked: Vec<_> = src.requests.lock().unwrap().clone();
        asked.sort();
        let mut want: Vec<_> = list[..3].iter().map(|f| ("100".to_string(), f.offset, f.size)).collect();
        want.sort();
        assert_eq!(asked, want);
    }

    #[tokio::test]
    async fn a_wrong_md5_is_corrupt_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let (b, list) = setup(&[("a.bin", vec![1u8; 100])]);
        let src = MemRanges::new(b.bins.clone());
        *src.corrupt.lock().unwrap() = true;
        let r = run_install(&list, &src, tmp.path()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
        assert!(!tmp.path().join("a.bin").exists());
        assert!(!tmp.path().join("a.bin.wgl-part").exists());
        assert!(!load_journal(tmp.path()).done.contains("a.bin"));
        // A manifest MD5 that doesn't match the data is caught the same way.
        *src.corrupt.lock().unwrap() = false;
        let mut wrong = list.clone();
        wrong[0].hash = testkit::md5_hex(b"not the file");
        assert!(matches!(run_install(&wrong, &src, tmp.path()).await, Err(StoreError::Corrupt(_))));
        assert!(!tmp.path().join("a.bin").exists());
        run_install(&list, &src, tmp.path()).await.unwrap();
        assert!(run_verify(&list, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_short_range_is_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let (b, mut list) = setup(&[("a.bin", vec![1u8; 100])]);
        // The manifest claims more bytes than main.bin holds.
        list[0].offset = b.bins["100"].len() as u64 - 50;
        let src = MemRanges::new(b.bins.clone());
        assert!(matches!(run_install(&list, &src, tmp.path()).await, Err(StoreError::Corrupt(_))));
        assert!(!tmp.path().join("a.bin").exists());
    }

    #[tokio::test]
    async fn damage_is_found_by_verify_and_fixed_by_reinstalling() {
        let tmp = tempfile::tempdir().unwrap();
        let (b, list) = setup(&files());
        let src = MemRanges::new(b.bins.clone());
        run_install(&list, &src, tmp.path()).await.unwrap();
        std::fs::write(tmp.path().join("Data").join("level1.pak"), vec![4u8; 900]).unwrap();
        let report = run_verify(&list, tmp.path()).await;
        assert_eq!(report.bad_files, vec!["Data/level1.pak"]);
        forget(tmp.path(), &report.bad_files).unwrap();
        run_install(&list, &src, tmp.path()).await.unwrap();
        assert!(run_verify(&list, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_path_escaping_the_folder_is_refused_before_anything_is_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("game");
        let (b, list) = setup(&[("ok.txt", b"fine".to_vec()), ("../evil.dll", b"bad".to_vec())]);
        let src = MemRanges::new(b.bins.clone());
        assert!(matches!(run_install(&list, &src, &dir).await, Err(StoreError::Corrupt(_))));
        assert!(!tmp.path().join("evil.dll").exists());
        assert!(!dir.join("ok.txt").exists());
        assert!(src.requests.lock().unwrap().is_empty());
    }

    // --- CDN ---

    fn cdn<'a>(server: &MockServer, prefixes: &[&str]) -> CdnChunkSource<'a> {
        let eps = prefixes
            .iter()
            .map(|p| Endpoint {
                url_format: "{base}{path}?token={token}".into(),
                parameters: [("base", server.uri()), ("path", format!("{p}/")), ("token", "secret-token".into())]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            })
            .collect();
        let mut s = CdnChunkSource::with_links(reqwest::Client::new(), [("100".to_string(), eps)].into());
        s.retry_pause = Duration::from_millis(10);
        s
    }

    #[tokio::test]
    async fn range_requests_ask_main_bin_for_exactly_the_files_bytes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/e1/main.bin"))
            .and(header("range", "bytes=10-19"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"0123456789".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(cdn(&server, &["/e1"]).fetch_range("100", 10, 10).await.unwrap(), b"0123456789");
    }

    #[tokio::test]
    async fn a_server_ignoring_the_range_is_skipped_and_5xx_rotates() {
        let server = MockServer::start().await;
        // e1 sends the whole main.bin (200), e2 fails, e3 answers properly.
        Mock::given(method("GET")).and(path("/e1/main.bin")).respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 64])).mount(&server).await;
        Mock::given(method("GET")).and(path("/e2/main.bin")).respond_with(ResponseTemplate::new(503)).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/e3/main.bin"))
            .and(header("range", "bytes=4-7"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"abcd".to_vec()))
            .mount(&server)
            .await;
        assert_eq!(cdn(&server, &["/e1", "/e2", "/e3"]).fetch_range("100", 4, 4).await.unwrap(), b"abcd");
    }

    #[tokio::test]
    async fn a_rejected_range_request_is_auth_expired_and_errors_hide_the_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/e1/main.bin")).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        assert_eq!(cdn(&server, &["/e1"]).fetch_range("100", 0, 4).await.unwrap_err(), StoreError::AuthExpired);
        Mock::given(method("GET")).and(path("/e2/main.bin")).respond_with(ResponseTemplate::new(500)).mount(&server).await;
        let err = cdn(&server, &["/e2"]).fetch_range("100", 0, 4).await.unwrap_err();
        assert!(matches!(err, StoreError::Network(_)), "{err:?}");
        let text = err.to_string();
        assert!(!text.contains("secret-token") && !text.contains("127.0.0.1"), "{text}");
    }
}
