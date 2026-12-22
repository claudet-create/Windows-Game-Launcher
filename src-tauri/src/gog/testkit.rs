//! Test-only writer for GOG data, following docs/reference/gog-api.md, so engine tests run against
//! realistic data: generation 2 (zlib JSON build and depot manifests, zlib chunks) and generation 1
//! (a product manifest, plain JSON depot manifests and one `main.bin` per product).

use std::collections::HashMap;
use std::io::Write;

use md5::Digest;
use serde_json::{json, Value};

use super::engine::GogChunkSource;
use super::manifest::{parse_depot, parse_zlib_json, DepotFile, GogChunk};
use crate::store::StoreError;

pub const CHUNK_WINDOW: usize = 1024;

pub fn zlib(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

pub fn md5_hex(data: &[u8]) -> String {
    hex::encode(md5::Md5::digest(data))
}

pub struct BuiltDepot {
    /// The zlib JSON depot manifest.
    pub manifest: Vec<u8>,
    /// Its name on the CDN (`content-system/v2/meta/<ab>/<cd>/<hash>`).
    pub hash: String,
    /// Compressed chunks by compressed MD5.
    pub chunks: HashMap<String, Vec<u8>>,
    pub size: u64,
}

/// A depot manifest for `files` (path, contents). Each file is split into its own chunks; files of
/// more than one chunk carry a whole-file `md5` (as GOG's do), single-chunk files don't. Paths in
/// `support` get the `support` flag.
pub fn depot(files: &[(&str, Vec<u8>)], support: &[&str]) -> BuiltDepot {
    let mut chunks = HashMap::new();
    let mut items = vec![json!({"type": "DepotDirectory", "path": "Data"})];
    let mut size = 0u64;
    for (path, data) in files {
        let mut list = Vec::new();
        for piece in data.chunks(CHUNK_WINDOW) {
            let packed = zlib(piece);
            let cmd5 = md5_hex(&packed);
            list.push(json!({
                "md5": md5_hex(piece), "compressedMd5": cmd5,
                "size": piece.len(), "compressedSize": packed.len()
            }));
            chunks.insert(cmd5, packed);
        }
        let mut item = json!({
            "type": "DepotFile",
            "path": path.replace('/', "\\"),
            "chunks": list,
            "flags": if support.contains(path) { vec!["support"] } else { vec![] },
        });
        if data.len() > CHUNK_WINDOW || data.is_empty() {
            item["md5"] = json!(md5_hex(data));
        }
        items.push(item);
        size += data.len() as u64;
    }
    let manifest = zlib(json!({"version": 2, "depot": {"items": items}}).to_string().as_bytes());
    BuiltDepot { hash: md5_hex(&manifest), manifest, chunks, size }
}

/// A build manifest's `depots[]` entry.
pub fn depot_ref(product: &str, languages: &[&str], bitness: &[&str], hash: &str, size: u64) -> Value {
    json!({
        "productId": product, "languages": languages, "osBitness": bitness,
        "manifest": hash, "size": size, "compressedSize": size
    })
}

/// A zlib JSON build manifest.
pub fn build_manifest(base: &str, build_id: &str, depots: Vec<Value>, dependencies: &[&str]) -> Vec<u8> {
    let v = json!({
        "version": 2, "baseProductId": base, "buildId": build_id, "installDirectory": "Test Game",
        "platform": "windows", "depots": depots, "dependencies": dependencies,
        "products": [{"productId": base, "name": "Test Game"}]
    });
    zlib(v.to_string().as_bytes())
}

/// The files of a built depot, as the store reads them.
pub fn depot_files(b: &BuiltDepot, product: &str) -> Vec<DepotFile> {
    parse_depot(&parse_zlib_json(&b.manifest).unwrap(), product).unwrap()
}

// --- Generation 1 ---

/// Gap left between files in a `main.bin`, so a wrong offset reads the wrong bytes.
const V1_GAP: usize = 7;

/// A generation 1 build in GOG's real shape (see gen1-real-shape notes): one `main.bin` per
/// product and plain JSON depot manifests (`{version: 1, depot: {name, files}}`) by name.
#[derive(Default)]
pub struct V1Build {
    pub bins: HashMap<String, Vec<u8>>,
    pub depots: HashMap<String, Vec<u8>>,
}

impl V1Build {
    /// Adds `files` (path, contents) to depot manifest `name` of `product`, stored in that
    /// product's main.bin. Returns the size added.
    pub fn depot(&mut self, product: &str, name: &str, files: &[(&str, Vec<u8>)], support: &[&str]) -> u64 {
        self.depot_in(product, product, name, files, support)
    }

    /// `depot`, with the file data stored in `bin_product`'s main.bin (GOG's DLC depots can point
    /// at the base game's). Adding to an existing `name` appends to its file list.
    ///
    /// Normal files get `"/dir/file"` paths; support files get `"<product>/file"` paths and
    /// `support: true`; empty files are just `{path, size: 0}`.
    pub fn depot_in(
        &mut self,
        product: &str,
        bin_product: &str,
        name: &str,
        files: &[(&str, Vec<u8>)],
        support: &[&str],
    ) -> u64 {
        let bin = self.bins.entry(bin_product.to_string()).or_default();
        let mut list: Vec<Value> = match self.depots.get(name) {
            Some(b) => serde_json::from_slice::<Value>(b).unwrap()["depot"]["files"].as_array().unwrap().clone(),
            None => vec![json!({"path": "/Data", "directory": true})],
        };
        let mut size = 0u64;
        for (path, data) in files {
            let is_support = support.contains(path);
            if data.is_empty() && !is_support {
                list.push(json!({"path": format!("/{path}"), "size": 0}));
                continue;
            }
            bin.resize(bin.len() + V1_GAP, 0xEE);
            let offset = bin.len();
            bin.extend_from_slice(data);
            let shown = if is_support { format!("{product}/{path}") } else { format!("/{path}") };
            let mut item = json!({
                "size": data.len(), "path": shown, "hash": md5_hex(data),
                "url": format!("{bin_product}/main.bin"), "offset": offset
            });
            if is_support {
                item["support"] = json!(true);
            }
            list.push(item);
            size += data.len() as u64;
        }
        let manifest = json!({"version": 1, "depot": {"name": "Test Game", "files": list}});
        self.depots.insert(name.to_string(), manifest.to_string().into_bytes());
        size
    }
}

/// A product manifest's `depots[]` entry (size as text, as GOG sends it).
pub fn v1_depot_ref(game_ids: &[&str], languages: &[&str], manifest: &str, size: u64) -> Value {
    json!({
        "languages": languages, "size": size.to_string(), "gameIDs": game_ids,
        "systems": ["Windows"], "manifest": manifest
    })
}

/// A product manifest (`repository.json`, plain JSON; the timestamp is a number).
pub fn v1_product_manifest(root: &str, timestamp: u64, depots: Vec<Value>) -> Vec<u8> {
    json!({
        "version": 1,
        "product": {
            "timestamp": timestamp, "depots": depots,
            "support_commands": [{"languages": ["Neutral"], "executable": "/galaxy_test.exe", "gameID": root, "systems": ["Windows"], "argument": ""}],
            "installDirectory": "Test Game", "rootGameID": root,
            "gameIDs": [{"dependencies": [], "gameID": root, "name": {"en": "Test Game"}, "standalone": true}],
            "projectName": "Test Game"
        }
    })
    .to_string()
    .into_bytes()
}

/// Serves byte ranges of `main.bin`s from memory and records each `(product, offset, size)`.
pub struct MemRanges {
    pub bins: HashMap<String, Vec<u8>>,
    pub requests: std::sync::Mutex<Vec<(String, u64, u64)>>,
    /// Flip a byte of every range served.
    pub corrupt: std::sync::Mutex<bool>,
}

impl MemRanges {
    pub fn new(bins: HashMap<String, Vec<u8>>) -> Self {
        MemRanges { bins, requests: Default::default(), corrupt: Default::default() }
    }
}

#[async_trait::async_trait]
impl super::v1::V1RangeSource for MemRanges {
    async fn fetch_range(&self, product: &str, offset: u64, size: u64) -> Result<Vec<u8>, StoreError> {
        self.requests.lock().unwrap().push((product.to_string(), offset, size));
        let bin = self.bins.get(product).ok_or_else(|| StoreError::Network("404".into()))?;
        let start = (offset as usize).min(bin.len());
        let end = (offset as usize).saturating_add(size as usize).min(bin.len());
        let mut data = bin[start..end].to_vec();
        if *self.corrupt.lock().unwrap() {
            if let Some(b) = data.first_mut() {
                *b ^= 0xFF;
            }
        }
        Ok(data)
    }
}

/// Serves compressed chunks from memory and records which were fetched.
pub struct MemChunks {
    pub chunks: HashMap<String, Vec<u8>>,
    pub fetched: std::sync::Mutex<Vec<String>>,
    pub corrupt: std::sync::Mutex<Option<String>>,
}

impl MemChunks {
    pub fn new(chunks: HashMap<String, Vec<u8>>) -> Self {
        MemChunks { chunks, fetched: Default::default(), corrupt: Default::default() }
    }
}

#[async_trait::async_trait]
impl GogChunkSource for MemChunks {
    async fn fetch(&self, _product_id: &str, chunk: &GogChunk) -> Result<Vec<u8>, StoreError> {
        self.fetched.lock().unwrap().push(chunk.compressed_md5.clone());
        let mut data =
            self.chunks.get(&chunk.compressed_md5).cloned().ok_or_else(|| StoreError::Network("404".into()))?;
        if self.corrupt.lock().unwrap().as_deref() == Some(chunk.compressed_md5.as_str()) {
            let last = data.len() - 1;
            data[last] ^= 0xFF;
        }
        Ok(data)
    }
}
