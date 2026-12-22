//! Turns GOG depot files into files on disk through the shared install engine: chunks come from
//! GOG's CDN (zlib, MD5 checked before and after unpacking), files are MD5 checked before the
//! rename, and the journal's `hashes` hold file MD5s.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use md5::Digest;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::builds::text;
use super::manifest::{galaxy_path, DepotFile, GogChunk};
use crate::install::engine::{self as shared, ChunkFetcher, FileCheck, HashAlgo, Part, Plan, PlanFile};
use crate::install::EngineEnv;
use crate::store::{InstalledBuild, ProgressSink, StoreError, VerifyReport};

/// Requests per chunk before giving up, rotating through the endpoints.
const CDN_TRIES: usize = 5;

/// One CDN from `secure_link`: a URL template and its values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url_format: String,
    pub parameters: HashMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecureLinks {
    pub urls: Vec<Endpoint>,
}

impl SecureLinks {
    /// Reads a `secure_link` response.
    pub fn parse(v: &Value) -> SecureLinks {
        let urls = v
            .get("urls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|u| {
                let url_format = u.get("url_format")?.as_str()?.to_string();
                let parameters = u
                    .get("parameters")
                    .and_then(Value::as_object)
                    .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), text(Some(v))?))).collect())
                    .unwrap_or_default();
                Some(Endpoint { url_format, parameters })
            })
            .collect();
        SecureLinks { urls }
    }
}

/// The URL of a chunk on one CDN: `parameters.path` gets `/<ab>/<cd>/<compressed_md5>` appended,
/// then every `{key}` in `url_format` is replaced by its value.
pub fn chunk_url(ep: &Endpoint, compressed_md5: &str) -> String {
    endpoint_url(ep, &format!("/{}", galaxy_path(compressed_md5)))
}

/// The URL of a file on one CDN: `suffix` is appended to `parameters.path`, then every `{key}` in
/// `url_format` is replaced by its value.
pub fn endpoint_url(ep: &Endpoint, suffix: &str) -> String {
    let mut params = ep.parameters.clone();
    params.entry("path".to_string()).or_default().push_str(suffix);
    // One pass, so a value that happens to contain `{x}` is never expanded again.
    let mut url = String::new();
    let mut rest = ep.url_format.as_str();
    while let Some(open) = rest.find('{') {
        url.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}').map(|close| (&after[..close], close)) {
            Some((key, close)) if params.contains_key(key) => {
                url.push_str(&params[key]);
                rest = &after[close + 1..];
            }
            _ => {
                url.push('{');
                rest = after;
            }
        }
    }
    url.push_str(rest);
    collapse_slashes(&url)
}

/// `https://cdn//p` → `https://cdn/p` (a template's own `/` before a `/`-led path); the query is
/// left alone.
fn collapse_slashes(url: &str) -> String {
    let (head, query) = url.split_at(url.find('?').unwrap_or(url.len()));
    let (scheme, rest) = head.split_at(head.find("://").map(|i| i + 3).unwrap_or(0));
    let mut out = String::with_capacity(url.len());
    out.push_str(scheme);
    let mut prev_slash = false;
    for ch in rest.chars() {
        if ch == '/' && prev_slash {
            continue;
        }
        prev_slash = ch == '/';
        out.push(ch);
    }
    out.push_str(query);
    out
}

#[async_trait::async_trait]
pub trait GogChunkSource: Send + Sync {
    /// Returns a chunk as stored on the CDN (zlib). `product_id` is the product whose depot lists it.
    async fn fetch(&self, product_id: &str, chunk: &GogChunk) -> Result<Vec<u8>, StoreError>;
}

/// Where fresh `secure_link` endpoints come from (the store, with the account's token).
#[async_trait::async_trait]
pub trait SecureLinkSource: Send + Sync {
    async fn secure_links(&self, product_id: &str) -> Result<SecureLinks, StoreError>;
}

/// Downloads chunks from GOG's CDNs, rotating endpoints on 5xx/network errors.
pub struct CdnChunkSource<'a> {
    http: reqwest::Client,
    links: std::sync::Mutex<HashMap<String, (u64, Arc<Vec<Endpoint>>)>>,
    provider: Option<&'a dyn SecureLinkSource>,
    renew: tokio::sync::Mutex<()>,
    /// Pause after every endpoint has failed once in a row.
    pub retry_pause: Duration,
    /// Longest wait for a response to start or for the next piece of its body.
    pub stall_timeout: Duration,
}

/// Longest wait for a response to start or for the next piece of its body. A download that keeps
/// making progress is never cut off by it, however long it takes.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Slowest transfer rate a chunk download is allowed before its overall cap is hit.
const MIN_RATE: f64 = 32.0 * 1024.0;

/// Overall cap for one chunk download: a minute plus the time to fetch it at 32 KiB/s, so big
/// chunks on slow links (8 run at once) aren't cut off at a fixed limit.
pub fn chunk_timeout(compressed_size: u64) -> Duration {
    Duration::from_secs(60) + Duration::from_secs_f64(compressed_size as f64 / MIN_RATE)
}

/// GET that gives up if the response doesn't start within `stall` (and, if given, once `total`
/// has passed). Errors never carry the URL.
pub(crate) async fn send_get(
    http: &reqwest::Client,
    url: &str,
    stall: Duration,
    total: Option<Duration>,
) -> Result<reqwest::Response, String> {
    send(http.get(url), stall, total).await
}

/// `send_get` for bytes `offset..offset+size` (`Range: bytes=<offset>-<offset+size-1>`; `size`
/// must not be 0).
pub(crate) async fn send_range_get(
    http: &reqwest::Client,
    url: &str,
    (offset, size): (u64, u64),
    stall: Duration,
    total: Option<Duration>,
) -> Result<reqwest::Response, String> {
    let range = format!("bytes={}-{}", offset, offset + size - 1);
    send(http.get(url).header(reqwest::header::RANGE, range), stall, total).await
}

async fn send(mut req: reqwest::RequestBuilder, stall: Duration, total: Option<Duration>) -> Result<reqwest::Response, String> {
    if let Some(t) = total {
        req = req.timeout(t);
    }
    match tokio::time::timeout(stall, req.send()).await {
        Err(_) => Err("GOG's server didn't answer in time".into()),
        Ok(Err(e)) => Err(e.without_url().to_string()),
        Ok(Ok(r)) => Ok(r),
    }
}

/// Reads a response body, failing only if no data arrives for `stall`. Errors never carry the URL.
pub(crate) async fn read_body(mut resp: reqwest::Response, stall: Duration) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(resp.content_length().unwrap_or(0).min(64 << 20) as usize);
    loop {
        match tokio::time::timeout(stall, resp.chunk()).await {
            Err(_) => return Err("the download from GOG stalled".into()),
            Ok(Err(e)) => return Err(e.without_url().to_string()),
            Ok(Ok(Some(b))) => out.extend_from_slice(&b),
            Ok(Ok(None)) => return Ok(out),
        }
    }
}

impl<'a> CdnChunkSource<'a> {
    /// Endpoints are asked from `provider` per product on first use, and again once if a CDN
    /// rejects the link.
    pub fn new(http: reqwest::Client, provider: &'a dyn SecureLinkSource) -> Self {
        Self::build(http, HashMap::new(), Some(provider))
    }

    /// Fixed endpoints per product.
    pub fn with_links(http: reqwest::Client, links: HashMap<String, Vec<Endpoint>>) -> Self {
        Self::build(http, links, None)
    }

    fn build(http: reqwest::Client, links: HashMap<String, Vec<Endpoint>>, provider: Option<&'a dyn SecureLinkSource>) -> Self {
        CdnChunkSource {
            http,
            links: std::sync::Mutex::new(links.into_iter().map(|(k, v)| (k, (0, Arc::new(v)))).collect()),
            provider,
            renew: tokio::sync::Mutex::new(()),
            retry_pause: Duration::from_secs(2),
            stall_timeout: STALL_TIMEOUT,
        }
    }
}

impl CdnChunkSource<'_> {
    /// The product's endpoints and their generation (bumped on every renewal).
    async fn endpoints(&self, product_id: &str) -> Result<(u64, Arc<Vec<Endpoint>>), StoreError> {
        let cached = self.links.lock().unwrap().get(product_id).cloned();
        if let Some(e) = cached {
            return Ok(e);
        }
        let Some(provider) = self.provider else {
            return Err(StoreError::Other("GOG gave no download servers for this game".into()));
        };
        let _one_at_a_time = self.renew.lock().await;
        let cached = self.links.lock().unwrap().get(product_id).cloned();
        if let Some(e) = cached {
            return Ok(e);
        }
        let e = (0, Arc::new(provider.secure_links(product_id).await?.urls));
        self.links.lock().unwrap().insert(product_id.to_string(), e.clone());
        Ok(e)
    }

    /// Asks for fresh endpoints unless another download already did since generation `seen`.
    async fn renew_links(&self, provider: &dyn SecureLinkSource, product_id: &str, seen: u64) -> Result<(), StoreError> {
        let _one_at_a_time = self.renew.lock().await;
        let current = self.links.lock().unwrap().get(product_id).map(|(g, _)| *g);
        if current.is_some_and(|g| g != seen) {
            return Ok(());
        }
        let urls = provider.secure_links(product_id).await?.urls;
        self.links.lock().unwrap().insert(product_id.to_string(), (seen + 1, Arc::new(urls)));
        Ok(())
    }

    async fn try_endpoints(&self, eps: &[Endpoint], req: &CdnRequest<'_>) -> Result<Vec<u8>, StoreError> {
        if eps.is_empty() {
            return Err(StoreError::Network("GOG gave no download servers".into()));
        }
        let mut last = String::new();
        for attempt in 0..CDN_TRIES {
            if attempt > 0 && attempt % eps.len() == 0 {
                tokio::time::sleep(self.retry_pause).await;
            }
            let url = (req.url)(&eps[attempt % eps.len()]);
            let total = Some(chunk_timeout(req.size));
            let sent = match req.range {
                Some(range) => send_range_get(&self.http, &url, range, self.stall_timeout, total).await,
                None => send_get(&self.http, &url, self.stall_timeout, total).await,
            };
            match sent {
                Ok(r) if r.status().is_success() => {
                    if let Some((offset, size)) = req.range {
                        // A server that ignores `Range` would send all of main.bin.
                        let partial = r.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                        if !partial && !(offset == 0 && r.content_length() == Some(size)) {
                            last = "GOG's download server ignored the requested byte range".into();
                            continue;
                        }
                    }
                    match read_body(r, self.stall_timeout).await {
                        Ok(b) => return Ok(b),
                        Err(e) => last = e,
                    }
                }
                Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED || r.status() == reqwest::StatusCode::FORBIDDEN => {
                    return Err(StoreError::AuthExpired);
                }
                Ok(r) => last = format!("GOG's download server returned {}", r.status()),
                Err(e) => last = e,
            }
        }
        Err(StoreError::Network(last))
    }

    /// Fetches `req` from the product's endpoints, rotating on 5xx/network errors and renewing a
    /// rejected link once.
    pub(crate) async fn fetch_from(&self, product_id: &str, req: &CdnRequest<'_>) -> Result<Vec<u8>, StoreError> {
        let mut renewed = false;
        loop {
            let (generation, eps) = self.endpoints(product_id).await?;
            match self.try_endpoints(&eps, req).await {
                // Links expire; a rejected one is renewed once before it counts as a sign-in problem.
                Err(StoreError::AuthExpired) if !renewed && self.provider.is_some() => {
                    self.renew_links(self.provider.unwrap(), product_id, generation).await?;
                    renewed = true;
                }
                r => return r,
            }
        }
    }
}

/// One download to try on each endpoint of a product.
pub(crate) struct CdnRequest<'r> {
    /// The file's URL on an endpoint.
    pub url: &'r (dyn Fn(&Endpoint) -> String + Send + Sync),
    /// `(offset, size)` for a byte-range request.
    pub range: Option<(u64, u64)>,
    /// Bytes expected (sets the overall time limit).
    pub size: u64,
}

#[async_trait::async_trait]
impl GogChunkSource for CdnChunkSource<'_> {
    async fn fetch(&self, product_id: &str, chunk: &GogChunk) -> Result<Vec<u8>, StoreError> {
        let url = |ep: &Endpoint| chunk_url(ep, &chunk.compressed_md5);
        self.fetch_from(product_id, &CdnRequest { url: &url, range: None, size: chunk.compressed_size }).await
    }
}

fn md5_hex(b: &[u8]) -> String {
    hex::encode(md5::Md5::digest(b))
}

fn digest(hex_md5: &str, path: &str) -> Result<Vec<u8>, StoreError> {
    hex::decode(hex_md5)
        .ok()
        .filter(|d| d.len() == 16)
        .ok_or_else(|| StoreError::Corrupt(format!("{path} has a bad checksum in its manifest")))
}

/// The depot files as a shared install plan (support files left out; a path listed twice — a DLC
/// replacing a base file — uses the later listing). Chunk `i` of the plan is `table[i]`.
fn plan(files: &[DepotFile], build_id: &str) -> Result<(Plan, Vec<(String, GogChunk)>), StoreError> {
    let mut by_path: HashMap<String, usize> = HashMap::new();
    let mut chosen: Vec<&DepotFile> = Vec::new();
    for f in files.iter().filter(|f| !f.support) {
        match by_path.get(&f.path.to_lowercase()) {
            Some(&i) => chosen[i] = f,
            None => {
                by_path.insert(f.path.to_lowercase(), chosen.len());
                chosen.push(f);
            }
        }
    }
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut table: Vec<(String, GogChunk)> = Vec::new();
    let mut out = Vec::with_capacity(chosen.len());
    for f in chosen {
        let mut parts = Vec::with_capacity(f.chunks.len());
        for c in &f.chunks {
            let chunk = *index.entry(c.compressed_md5.as_str()).or_insert_with(|| {
                table.push((f.product_id.clone(), c.clone()));
                table.len() - 1
            });
            parts.push(Part { chunk, offset: 0, size: c.size as usize });
        }
        let size: u64 = f.chunks.iter().map(|c| c.size).sum();
        let check = match &f.md5 {
            Some(m) => FileCheck::whole(HashAlgo::Md5, size, digest(m, &f.path)?),
            // No whole-file MD5: each chunk's unpacked MD5 covers its part of the file.
            None => FileCheck {
                algo: HashAlgo::Md5,
                segments: f.chunks.iter().map(|c| Ok((c.size, digest(&c.md5, &f.path)?))).collect::<Result<_, StoreError>>()?,
            },
        };
        out.push(PlanFile { path: f.path.clone(), size, check, parts, keep: false });
    }
    Ok((Plan { build: build_id.to_string(), files: out }, table))
}

struct GogFetcher<'a> {
    source: &'a dyn GogChunkSource,
    table: Vec<(String, GogChunk)>,
}

#[async_trait::async_trait]
impl ChunkFetcher for GogFetcher<'_> {
    async fn download(&self, chunk: usize) -> Result<Vec<u8>, StoreError> {
        let (product, c) = &self.table[chunk];
        self.source.fetch(product, c).await
    }

    fn decode(&self, chunk: usize, raw: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        let c = &self.table[chunk].1;
        let bad = || StoreError::Corrupt(format!("chunk {} failed its hash check", c.compressed_md5));
        if md5_hex(&raw) != c.compressed_md5 {
            return Err(bad());
        }
        let mut data = Vec::with_capacity(c.size as usize);
        flate2::read::ZlibDecoder::new(raw.as_slice())
            .take(c.size + 1)
            .read_to_end(&mut data)
            .map_err(|_| StoreError::Corrupt(format!("chunk {} can't be unpacked", c.compressed_md5)))?;
        if data.len() as u64 != c.size || md5_hex(&data) != c.md5 {
            return Err(bad());
        }
        Ok(data)
    }
}

pub async fn install(
    files: &[DepotFile],
    build_id: &str,
    dir: &Path,
    source: &dyn GogChunkSource,
    progress: ProgressSink,
    cancel: CancellationToken,
    env: &EngineEnv<'_>,
) -> Result<InstalledBuild, StoreError> {
    let (plan, table) = plan(files, build_id)?;
    shared::install(&plan, dir, &GogFetcher { source, table }, progress, cancel, env).await
}

pub async fn verify(
    files: &[DepotFile],
    dir: &Path,
    progress: ProgressSink,
    cancel: CancellationToken,
) -> Result<VerifyReport, StoreError> {
    shared::verify(&plan(files, "")?.0, dir, progress, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::RateLimiter;
    use crate::gog::testkit::{self, BuiltDepot, MemChunks};
    use crate::install::journal::{forget, load_journal};
    use crate::install::paths::safe_join;
    use crate::install::DEFAULT_CACHE_CAP;
    use crate::store::Progress;
    use wiremock::matchers::{method, path};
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

    fn setup(f: &[(&str, Vec<u8>)]) -> (BuiltDepot, Vec<DepotFile>, MemChunks) {
        let d = testkit::depot(f, &["support/icon.ico"]);
        let list = testkit::depot_files(&d, "100");
        let src = MemChunks::new(d.chunks.clone());
        (d, list, src)
    }

    async fn run_install(
        files: &[DepotFile],
        build: &str,
        src: &dyn GogChunkSource,
        dir: &Path,
    ) -> Result<InstalledBuild, StoreError> {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        let limiter = RateLimiter::new(None);
        let free = Free(u64::MAX);
        let env = EngineEnv { limiter: &limiter, free_space: &free, cache_cap: DEFAULT_CACHE_CAP };
        install(files, build, dir, src, tx, CancellationToken::new(), &env).await
    }

    async fn run_verify(files: &[DepotFile], dir: &Path) -> VerifyReport {
        let (tx, _rx) = tokio::sync::watch::channel(Progress::default());
        verify(files, dir, tx, CancellationToken::new()).await.unwrap()
    }

    fn ep(format: &str, params: &[(&str, &str)]) -> Endpoint {
        Endpoint { url_format: format.into(), parameters: params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
    }

    #[test]
    fn chunk_url_appends_the_galaxy_path_to_the_path_parameter() {
        let md5 = "abcd0123456789abcdef0123456789ab";
        assert_eq!(
            chunk_url(&ep("https://cdn/{path}?t={token}", &[("path", "/p"), ("token", "x")]), md5),
            format!("https://cdn/p/ab/cd/{md5}?t=x")
        );
        // GOG's own shape: the path follows the token directly.
        assert_eq!(
            chunk_url(
                &ep("{base_url}/token=nva={expires_at}~token={token}{path}", &[
                    ("base_url", "https://gog-cdn-fastly.gog.com"),
                    ("expires_at", "1700000000"),
                    ("token", "tok"),
                    ("path", "/content-system/v2/store/100")
                ]),
                md5
            ),
            format!("https://gog-cdn-fastly.gog.com/token=nva=1700000000~token=tok/content-system/v2/store/100/ab/cd/{md5}")
        );
    }

    #[test]
    fn secure_links_are_read_with_number_parameters_as_text() {
        let v = serde_json::json!({"urls": [
            {"endpoint_name": "fastly", "url_format": "{base_url}{path}", "parameters": {"base_url": "https://c", "path": "/p", "expires_at": 17}},
            {"url_format": 5}
        ]});
        let links = SecureLinks::parse(&v);
        assert_eq!(links.urls.len(), 1);
        assert_eq!(links.urls[0].parameters["expires_at"], "17");
    }

    #[tokio::test]
    async fn installs_every_file_skips_support_files_and_verifies() {
        let tmp = tempfile::tempdir().unwrap();
        let f = files();
        let (_d, list, src) = setup(&f);
        let built = run_install(&list, "build-1", &src, tmp.path()).await.unwrap();
        assert_eq!(built.build, "build-1");
        assert_eq!(built.size, 5000 + 900 + 8);
        for (p, data) in &f[..4] {
            assert_eq!(&std::fs::read(safe_join(tmp.path(), p).unwrap()).unwrap(), data, "{p}");
        }
        assert!(!tmp.path().join("support").exists(), "support files are not installed");
        assert!(run_verify(&list, tmp.path()).await.ok);
        // The journal holds file MD5s.
        let j = load_journal(tmp.path());
        assert_eq!(j.hashes["Game.exe"], testkit::md5_hex(&f[0].1));
    }

    #[tokio::test]
    async fn damage_is_found_by_verify_and_fixed_by_reinstalling() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d, list, src) = setup(&files());
        run_install(&list, "build-1", &src, tmp.path()).await.unwrap();
        // Same size, different bytes: one single-chunk file (checked by chunk MD5), one multi-chunk file.
        std::fs::write(tmp.path().join("Data").join("level1.pak"), vec![4u8; 900]).unwrap();
        let mut exe = std::fs::read(tmp.path().join("Game.exe")).unwrap();
        exe[4999] ^= 1;
        std::fs::write(tmp.path().join("Game.exe"), exe).unwrap();
        let report = run_verify(&list, tmp.path()).await;
        assert!(!report.ok);
        assert_eq!(report.bad_files, vec!["Game.exe", "Data/level1.pak"]);
        forget(tmp.path(), &report.bad_files).unwrap();
        run_install(&list, "build-1", &src, tmp.path()).await.unwrap();
        assert!(run_verify(&list, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_chunk_with_a_wrong_compressed_md5_is_corrupt_and_not_journaled() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d, list, src) = setup(&[("a.bin", vec![1u8; 100])]);
        *src.corrupt.lock().unwrap() = Some(list[0].chunks[0].compressed_md5.clone());
        let r = run_install(&list, "b", &src, tmp.path()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
        assert!(!tmp.path().join("a.bin").exists());
        assert!(!tmp.path().join("a.bin.wgl-part").exists());
        assert!(!load_journal(tmp.path()).done.contains("a.bin"));
        *src.corrupt.lock().unwrap() = None;
        run_install(&list, "b", &src, tmp.path()).await.unwrap();
        assert!(run_verify(&list, tmp.path()).await.ok);
    }

    #[tokio::test]
    async fn a_chunk_whose_unpacked_md5_is_wrong_is_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d, mut list, src) = setup(&[("a.bin", vec![1u8; 100])]);
        list[0].chunks[0].md5 = testkit::md5_hex(b"something else");
        let r = run_install(&list, "b", &src, tmp.path()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
        assert!(!tmp.path().join("a.bin").exists());
    }

    #[tokio::test]
    async fn a_wrong_file_md5_is_caught_before_the_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d, mut list, src) = setup(&[("big.bin", vec![1u8; 3000])]);
        list[0].md5 = Some(testkit::md5_hex(b"not the file"));
        let r = run_install(&list, "b", &src, tmp.path()).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
        assert!(!tmp.path().join("big.bin").exists());
    }

    #[tokio::test]
    async fn a_depot_path_escaping_the_folder_writes_nothing_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("game");
        let (_d, list, src) = setup(&[("ok.txt", b"fine".to_vec()), ("../evil.dll", b"bad".to_vec())]);
        let r = run_install(&list, "b", &src, &dir).await;
        assert!(matches!(r, Err(StoreError::Corrupt(_))), "{r:?}");
        assert!(!tmp.path().join("evil.dll").exists());
        assert!(!dir.join("ok.txt").exists(), "nothing is written before every path is checked");
        assert!(src.fetched.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_keeps_unchanged_files_and_removes_dropped_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d1, l1, s1) = setup(&[("keep.bin", vec![1u8; 1500]), ("old.bin", vec![2u8; 100])]);
        run_install(&l1, "build-1", &s1, tmp.path()).await.unwrap();
        let (_d2, l2, s2) = setup(&[("keep.bin", vec![1u8; 1500]), ("new.bin", vec![3u8; 100])]);
        let built = run_install(&l2, "build-2", &s2, tmp.path()).await.unwrap();
        assert_eq!(built.build, "build-2");
        let keep: Vec<_> = l2[0].chunks.iter().map(|c| c.compressed_md5.clone()).collect();
        assert!(keep.iter().all(|c| !s2.fetched.lock().unwrap().contains(c)));
        assert!(!tmp.path().join("old.bin").exists());
        assert_eq!(std::fs::read(tmp.path().join("new.bin")).unwrap(), vec![3u8; 100]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn update_trusts_unchanged_files_without_reading_them() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (_d1, l1, s1) = setup(&[("keep.bin", vec![1u8; 1500]), ("old.bin", vec![2u8; 100])]);
        run_install(&l1, "build-1", &s1, tmp.path()).await.unwrap();
        // Hold keep.bin open with no sharing: any attempt to read or replace it fails.
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(tmp.path().join("keep.bin")).unwrap();
        let (_d2, l2, s2) = setup(&[("keep.bin", vec![1u8; 1500]), ("new.bin", vec![3u8; 100])]);
        run_install(&l2, "build-2", &s2, tmp.path()).await.unwrap();
        let keep: Vec<_> = l2[0].chunks.iter().map(|c| c.compressed_md5.clone()).collect();
        assert!(keep.iter().all(|c| !s2.fetched.lock().unwrap().contains(c)));
    }

    // --- CDN ---

    fn one_chunk() -> (GogChunk, Vec<u8>) {
        let data = vec![7u8; 600];
        let packed = testkit::zlib(&data);
        let c = GogChunk {
            md5: testkit::md5_hex(&data),
            compressed_md5: testkit::md5_hex(&packed),
            size: 600,
            compressed_size: packed.len() as u64,
        };
        (c, packed)
    }

    fn endpoint(server: &MockServer, prefix: &str) -> Endpoint {
        ep("{base}{path}?token={token}", &[("base", &server.uri()), ("path", prefix), ("token", "secret-token")])
    }

    fn cdn<'a>(server: &MockServer, prefixes: &[&str]) -> CdnChunkSource<'a> {
        let eps = prefixes.iter().map(|p| endpoint(server, p)).collect();
        let mut s = CdnChunkSource::with_links(reqwest::Client::new(), [("100".to_string(), eps)].into());
        s.retry_pause = Duration::from_millis(10);
        s
    }

    fn chunk_path(prefix: &str, c: &GogChunk) -> String {
        format!("{prefix}/{}", crate::gog::manifest::galaxy_path(&c.compressed_md5))
    }

    #[tokio::test]
    async fn a_failing_endpoint_is_skipped_for_the_next_one() {
        let server = MockServer::start().await;
        let (c, packed) = one_chunk();
        Mock::given(method("GET")).and(path(chunk_path("/e1", &c))).respond_with(ResponseTemplate::new(503)).expect(1).mount(&server).await;
        Mock::given(method("GET"))
            .and(path(chunk_path("/e2", &c)))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(packed.clone()))
            .mount(&server)
            .await;
        assert_eq!(cdn(&server, &["/e1", "/e2"]).fetch("100", &c).await.unwrap(), packed);
    }

    #[tokio::test]
    async fn a_rejected_cdn_link_is_auth_expired() {
        let server = MockServer::start().await;
        let (c, _) = one_chunk();
        Mock::given(method("GET")).and(path(chunk_path("/e1", &c))).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        Mock::given(method("GET")).and(path(chunk_path("/e2", &c))).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
        assert_eq!(cdn(&server, &["/e1", "/e2"]).fetch("100", &c).await.unwrap_err(), StoreError::AuthExpired);
    }

    #[tokio::test]
    async fn every_endpoint_failing_gives_up_after_five_tries_without_leaking_the_url() {
        let server = MockServer::start().await;
        let (c, _) = one_chunk();
        Mock::given(method("GET")).and(path(chunk_path("/e1", &c))).respond_with(ResponseTemplate::new(500)).expect(3).mount(&server).await;
        Mock::given(method("GET")).and(path(chunk_path("/e2", &c))).respond_with(ResponseTemplate::new(502)).expect(2).mount(&server).await;
        let err = cdn(&server, &["/e1", "/e2"]).fetch("100", &c).await.unwrap_err();
        assert!(matches!(err, StoreError::Network(_)), "{err:?}");
        let text = err.to_string();
        assert!(!text.contains("secret-token") && !text.contains("/e1") && !text.contains("127.0.0.1"), "{text}");
    }

    #[test]
    fn the_overall_chunk_limit_grows_with_the_chunk_size() {
        assert_eq!(chunk_timeout(0), Duration::from_secs(60));
        // A 10 MiB chunk gets 60 s + 320 s (10 MiB at 32 KiB/s).
        assert_eq!(chunk_timeout(10 << 20), Duration::from_secs(380));
        assert!(chunk_timeout(1 << 20) < chunk_timeout(2 << 20));
    }

    /// A raw HTTP server that sends a 200 with `body` in `pieces` pieces, `gap` apart. With
    /// `hang_after: Some(n)` it goes silent (connection open) after `n` pieces.
    async fn trickle_server(body: Vec<u8>, pieces: usize, gap: Duration, hang_after: Option<usize>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut req = [0u8; 4096];
                    let _ = sock.read(&mut req).await;
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    for (i, piece) in body.chunks(body.len().div_ceil(pieces)).enumerate() {
                        if hang_after == Some(i) {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            return;
                        }
                        tokio::time::sleep(gap).await;
                        if sock.write_all(piece).await.is_err() || sock.flush().await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    fn raw_cdn<'a>(base: &str, stall: Duration) -> CdnChunkSource<'a> {
        let e = ep("{base}{path}", &[("base", base), ("path", "/e")]);
        let mut s = CdnChunkSource::with_links(reqwest::Client::new(), [("100".to_string(), vec![e])].into());
        s.retry_pause = Duration::from_millis(10);
        s.stall_timeout = stall;
        s
    }

    #[tokio::test]
    async fn a_slow_body_that_keeps_arriving_is_not_cut_off() {
        let (c, _) = one_chunk();
        let body: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
        // 10 pieces 100 ms apart: about 1 s in all, over three times the 300 ms stall limit.
        let base = trickle_server(body.clone(), 10, Duration::from_millis(100), None).await;
        let started = std::time::Instant::now();
        assert_eq!(raw_cdn(&base, Duration::from_millis(300)).fetch("100", &c).await.unwrap(), body);
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    #[tokio::test]
    async fn a_stalled_body_fails_as_a_network_error_without_the_url() {
        let (c, _) = one_chunk();
        let base = trickle_server(vec![1u8; 2000], 10, Duration::from_millis(10), Some(3)).await;
        let err = raw_cdn(&base, Duration::from_millis(200)).fetch("100", &c).await.unwrap_err();
        assert!(matches!(err, StoreError::Network(_)), "{err:?}");
        assert!(!err.to_string().contains("127.0.0.1"), "{err}");
    }

    #[tokio::test]
    async fn a_server_that_never_answers_fails_as_a_network_error() {
        let server = MockServer::start().await;
        let (c, packed) = one_chunk();
        Mock::given(method("GET"))
            .and(path(chunk_path("/e1", &c)))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(packed).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let mut s = cdn(&server, &["/e1"]);
        s.stall_timeout = Duration::from_millis(100);
        let started = std::time::Instant::now();
        assert!(matches!(s.fetch("100", &c).await.unwrap_err(), StoreError::Network(_)));
        assert!(started.elapsed() < Duration::from_secs(4), "each try gives up at the stall limit");
    }

    struct Links {
        eps: Vec<Endpoint>,
        calls: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl SecureLinkSource for Links {
        async fn secure_links(&self, _product_id: &str) -> Result<SecureLinks, StoreError> {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            // The first link handed out has expired; later ones work.
            Ok(SecureLinks { urls: vec![self.eps[(*n - 1).min(1)].clone()] })
        }
    }

    #[tokio::test]
    async fn an_expired_link_is_renewed_once_before_giving_up() {
        let server = MockServer::start().await;
        let (c, packed) = one_chunk();
        Mock::given(method("GET")).and(path(chunk_path("/old", &c))).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        Mock::given(method("GET"))
            .and(path(chunk_path("/new", &c)))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(packed.clone()))
            .mount(&server)
            .await;
        let links = Links { eps: vec![endpoint(&server, "/old"), endpoint(&server, "/new")], calls: Default::default() };
        let src = CdnChunkSource::new(reqwest::Client::new(), &links);
        assert_eq!(src.fetch("100", &c).await.unwrap(), packed);
        assert_eq!(src.fetch("100", &c).await.unwrap(), packed);
        assert_eq!(*links.calls.lock().unwrap(), 2, "links are fetched once, renewed once, then reused");

        // A link that is still rejected after renewing is a real sign-in problem.
        let always_old = Links { eps: vec![endpoint(&server, "/old"), endpoint(&server, "/old")], calls: Default::default() };
        let src = CdnChunkSource::new(reqwest::Client::new(), &always_old);
        assert_eq!(src.fetch("100", &c).await.unwrap_err(), StoreError::AuthExpired);
    }

    #[tokio::test]
    async fn install_through_the_cdn_source_end_to_end() {
        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let (d, list, _) = setup(&[("a.bin", vec![9u8; 2500])]);
        for (cmd5, bytes) in &d.chunks {
            Mock::given(method("GET"))
                .and(path(format!("/e1/{}", crate::gog::manifest::galaxy_path(cmd5))))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                .mount(&server)
                .await;
        }
        let src = cdn(&server, &["/e1"]);
        run_install(&list, "b", &src, tmp.path()).await.unwrap();
        assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), vec![9u8; 2500]);
    }
}
