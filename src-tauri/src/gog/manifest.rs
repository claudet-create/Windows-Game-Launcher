//! GOG generation 2 manifests: the build manifest (which depots make up a build) and depot
//! manifests (which files, made of which chunks). Both are zlib-compressed JSON.

use std::collections::HashSet;
use std::io::Read;

use serde_json::Value;

use super::builds::text;
use crate::store::StoreError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepotRef {
    pub product_id: String,
    pub languages: Vec<String>,
    pub os_bitness: Vec<String>,
    /// The depot manifest's name on the CDN.
    pub manifest_hash: String,
    pub size: u64,
    /// Set for a redistributable depot (`__redist`): its name, listed as a prerequisite.
    pub redist: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildManifest {
    pub base_product_id: String,
    pub install_directory: String,
    pub build_id: String,
    pub depots: Vec<DepotRef>,
    /// Redistributables the build depends on (listed as prerequisites).
    pub dependencies: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GogChunk {
    /// MD5 of the unpacked bytes.
    pub md5: String,
    /// MD5 of the bytes as downloaded; also the chunk's name on the CDN.
    pub compressed_md5: String,
    pub size: u64,
    pub compressed_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepotFile {
    /// Relative path with `/` separators.
    pub path: String,
    pub md5: Option<String>,
    pub chunks: Vec<GogChunk>,
    /// An installer support file (not installed).
    pub support: bool,
    /// The product whose depot lists the file (its chunks are served under that product).
    pub product_id: String,
}

/// Largest unpacked manifest accepted.
const MAX_MANIFEST: u64 = 1 << 30;

/// Inflates a zlib JSON document (plain JSON is accepted too).
pub fn parse_zlib_json(bytes: &[u8]) -> Result<Value, StoreError> {
    let mut inflated = Vec::new();
    if flate2::read::ZlibDecoder::new(bytes).take(MAX_MANIFEST).read_to_end(&mut inflated).is_ok() {
        if let Ok(v) = serde_json::from_slice(&inflated) {
            return Ok(v);
        }
    }
    serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt("GOG sent a manifest that can't be read".into()))
}

/// `abcdef…` → `ab/cd/abcdef…`.
pub fn galaxy_path(hash: &str) -> String {
    match (hash.get(0..2), hash.get(2..4)) {
        (Some(a), Some(b)) => format!("{a}/{b}/{hash}"),
        _ => hash.to_string(),
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| text(Some(x))).collect()).unwrap_or_default()
}

fn corrupt(what: &str) -> StoreError {
    StoreError::Corrupt(format!("GOG {what} is missing required fields"))
}

impl BuildManifest {
    pub fn parse(v: &Value) -> Result<BuildManifest, StoreError> {
        let depots = v.get("depots").and_then(Value::as_array).ok_or_else(|| corrupt("build manifest"))?;
        let base_product_id = text(v.get("baseProductId")).ok_or_else(|| corrupt("build manifest"))?;
        let depots = depots
            .iter()
            .filter_map(|d| {
                let product_id = text(d.get("productId"))?;
                let redist = d
                    .get("redist")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| product_id.starts_with("__redist").then(|| product_id.clone()));
                Some(DepotRef {
                    languages: strings(d.get("languages")),
                    os_bitness: strings(d.get("osBitness")),
                    manifest_hash: d.get("manifest").and_then(Value::as_str)?.to_string(),
                    size: d.get("size").and_then(Value::as_u64).unwrap_or(0),
                    redist,
                    product_id,
                })
            })
            .collect();
        Ok(BuildManifest {
            base_product_id,
            install_directory: v.get("installDirectory").and_then(Value::as_str).unwrap_or("").to_string(),
            build_id: text(v.get("buildId")).unwrap_or_default(),
            depots,
            dependencies: strings(v.get("dependencies")),
        })
    }
}

fn parse_chunk(c: &Value) -> Option<GogChunk> {
    Some(GogChunk {
        md5: c.get("md5")?.as_str()?.to_lowercase(),
        compressed_md5: c.get("compressedMd5")?.as_str()?.to_lowercase(),
        size: c.get("size")?.as_u64()?,
        compressed_size: c.get("compressedSize")?.as_u64()?,
    })
}

/// The files of a depot manifest (`depot.items[]` of type `DepotFile`).
pub fn parse_depot(v: &Value, product_id: &str) -> Result<Vec<DepotFile>, StoreError> {
    let items = v
        .get("depot")
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| corrupt("depot manifest"))?;
    let mut files = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("DepotFile") {
            continue;
        }
        let path = item.get("path").and_then(Value::as_str).ok_or_else(|| corrupt("depot manifest"))?;
        // A file without its chunk list (e.g. one stored only in a small-files container) can't be
        // installed from chunks; treating it as empty would leave a broken file marked installed.
        let chunks = item
            .get("chunks")
            .and_then(Value::as_array)
            .ok_or_else(|| StoreError::Corrupt(format!("GOG lists {path} without its chunks")))?
            .iter()
            .map(parse_chunk)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| corrupt("depot manifest"))?;
        files.push(DepotFile {
            path: path.replace('\\', "/"),
            md5: item.get("md5").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_lowercase),
            chunks,
            support: strings(item.get("flags")).iter().any(|f| f == "support"),
            product_id: product_id.to_string(),
        });
    }
    Ok(files)
}

fn language_ok(langs: &[String], lang: &str) -> bool {
    let primary = lang.split('-').next().unwrap_or(lang);
    langs.is_empty()
        || langs.iter().any(|l| l == "*" || l.eq_ignore_ascii_case(lang) || l.eq_ignore_ascii_case(primary))
}

/// Depots to install (base game and owned DLC, language `*` or `lang`, 64-bit) and the names of
/// redistributable depots.
pub fn select_depots(m: &BuildManifest, owned: &HashSet<String>, lang: &str) -> (Vec<DepotRef>, Vec<String>) {
    let mut keep = Vec::new();
    let mut redist = Vec::new();
    for d in &m.depots {
        if let Some(name) = &d.redist {
            let name = name.trim_start_matches("__redist").trim_start_matches(['/', '\\']);
            let name = if name.is_empty() { d.product_id.as_str() } else { name };
            if !redist.iter().any(|r: &String| r == name) {
                redist.push(name.to_string());
            }
            continue;
        }
        let product_ok = d.product_id == m.base_product_id || owned.contains(&d.product_id);
        let bitness_ok = d.os_bitness.is_empty() || d.os_bitness.iter().any(|b| b == "64");
        if product_ok && bitness_ok && language_ok(&d.languages, lang) {
            keep.push(d.clone());
        }
    }
    (keep, redist)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gog::testkit;
    use serde_json::json;

    #[test]
    fn galaxy_path_splits_the_first_two_byte_pairs() {
        assert_eq!(galaxy_path("abcdef"), "ab/cd/abcdef");
    }

    #[test]
    fn zlib_json_inflates_and_plain_json_is_accepted_but_garbage_is_corrupt() {
        assert_eq!(parse_zlib_json(&testkit::zlib(br#"{"a":1}"#)).unwrap(), json!({"a": 1}));
        assert_eq!(parse_zlib_json(br#"{"b":2}"#).unwrap(), json!({"b": 2}));
        assert!(matches!(parse_zlib_json(b"\x78\x9c garbage"), Err(StoreError::Corrupt(_))));
    }

    fn sample() -> BuildManifest {
        let depots = vec![
            testkit::depot_ref("100", &["*"], &[], "h-base", 10),
            testkit::depot_ref("100", &["en-US"], &["64"], "h-en", 10),
            testkit::depot_ref("100", &["de-DE"], &[], "h-de", 10),
            testkit::depot_ref("100", &["*"], &["32"], "h-32", 10),
            testkit::depot_ref("200", &["*"], &[], "h-owned-dlc", 10),
            testkit::depot_ref("300", &["*"], &[], "h-unowned-dlc", 10),
            json!({"productId": "__redist", "redist": "MSVC2017_x64", "languages": ["*"], "manifest": "h-redist", "size": 5}),
        ];
        let bytes = testkit::build_manifest("100", "build-7", depots, &["DirectX"]);
        BuildManifest::parse(&parse_zlib_json(&bytes).unwrap()).unwrap()
    }

    #[test]
    fn the_build_manifest_is_read() {
        let m = sample();
        assert_eq!(m.base_product_id, "100");
        assert_eq!(m.build_id, "build-7");
        assert_eq!(m.install_directory, "Test Game");
        assert_eq!(m.dependencies, vec!["DirectX"]);
        assert_eq!(m.depots.len(), 7);
        assert_eq!(m.depots[1].os_bitness, vec!["64"]);
        assert_eq!(m.depots[6].redist.as_deref(), Some("MSVC2017_x64"));
        assert_eq!(m.depots[0].redist, None);
    }

    #[test]
    fn select_depots_keeps_base_and_owned_dlc_in_english_64_bit() {
        let owned: HashSet<String> = ["200".to_string()].into();
        let (keep, redist) = select_depots(&sample(), &owned, "en-US");
        let hashes: Vec<_> = keep.iter().map(|d| d.manifest_hash.as_str()).collect();
        assert_eq!(hashes, vec!["h-base", "h-en", "h-owned-dlc"]);
        assert_eq!(redist, vec!["MSVC2017_x64"]);
    }

    #[test]
    fn a_depot_file_list_is_read_with_flags_and_optional_md5() {
        let d = testkit::depot(
            &[("Bin/Game.exe", vec![1u8; 3000]), ("readme.txt", b"hi".to_vec()), ("support/setup.ico", b"i".to_vec())],
            &["support/setup.ico"],
        );
        let files = parse_depot(&parse_zlib_json(&d.manifest).unwrap(), "100").unwrap();
        assert_eq!(files.len(), 3, "directories are skipped");
        assert_eq!(files[0].path, "Bin/Game.exe");
        assert_eq!(files[0].chunks.len(), 3);
        assert_eq!(files[0].md5.as_deref(), Some(testkit::md5_hex(&[1u8; 3000]).as_str()));
        assert_eq!(files[0].chunks[0].size, 1024);
        assert!(files[0].chunks[0].compressed_size > 0);
        assert_eq!(files[0].product_id, "100");
        assert_eq!(files[1].md5, None);
        assert!(!files[1].support && files[2].support);
    }

    #[test]
    fn a_file_without_a_chunks_key_is_corrupt_but_an_empty_chunk_list_is_an_empty_file() {
        let missing = json!({"depot": {"items": [
            {"type": "DepotFile", "path": "Data\\small.ini", "sfcRef": {"offset": 0, "size": 12}}
        ]}});
        match parse_depot(&missing, "100") {
            Err(StoreError::Corrupt(msg)) => assert!(msg.contains("small.ini"), "{msg}"),
            other => panic!("expected Corrupt, got {other:?}"),
        }
        let not_a_list = json!({"depot": {"items": [{"type": "DepotFile", "path": "a.bin", "chunks": "x"}]}});
        assert!(matches!(parse_depot(&not_a_list, "100"), Err(StoreError::Corrupt(_))));

        let empty = json!({"depot": {"items": [
            {"type": "DepotFile", "path": "empty.cfg", "chunks": [], "md5": "d41d8cd98f00b204e9800998ecf8427e"}
        ]}});
        let files = parse_depot(&empty, "100").unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].chunks.is_empty());
        assert_eq!(files[0].path, "empty.cfg");
    }

    #[test]
    fn a_depot_manifest_without_items_is_corrupt() {
        assert!(matches!(parse_depot(&json!({"nope": 1}), "1"), Err(StoreError::Corrupt(_))));
        assert!(matches!(BuildManifest::parse(&json!({"buildId": "x"})), Err(StoreError::Corrupt(_))));
    }
}
