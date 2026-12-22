//! Epic manifest (binary and JSON) and chunk file parsing.
//! Ported from Legendary's legendary/models/{manifest,chunk,json_manifest}.py (GPL-3.0, (c) derrod).

use std::collections::HashMap;
use std::io::Read;

use serde_json::Value;
pub use sha1::Digest;

use crate::store::StoreError;

const MANIFEST_MAGIC: u32 = 0x44BE_C00C;
const CHUNK_MAGIC: u32 = 0xB1FE_3AA2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Guid(pub [u32; 4]);

impl Guid {
    pub fn hex(&self) -> String {
        self.0.iter().map(|x| format!("{x:08X}")).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkInfo {
    pub guid: Guid,
    pub hash: u64,
    pub sha1: [u8; 20],
    pub group: u8,
    pub window_size: u32,
    pub file_size: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkPart {
    pub guid: Guid,
    pub offset: u32,
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub sha1: [u8; 20],
    pub size: u64,
    pub parts: Vec<ChunkPart>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub app_name: String,
    pub build_version: String,
    pub launch_exe: String,
    pub launch_command: String,
    pub prereq_name: Option<String>,
    pub prereq_path: Option<String>,
    pub files: Vec<FileEntry>,
    pub chunks: HashMap<Guid, ChunkInfo>,
}

impl Manifest {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

fn corrupt(msg: impl Into<String>) -> StoreError {
    StoreError::Corrupt(msg.into())
}

/// Bounds-checked little-endian reader.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], StoreError> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len()).ok_or_else(|| corrupt("manifest is truncated"))?;
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn seek(&mut self, pos: usize) -> Result<(), StoreError> {
        if pos > self.buf.len() {
            return Err(corrupt("manifest is truncated"));
        }
        self.pos = pos;
        Ok(())
    }

    fn u8(&mut self) -> Result<u8, StoreError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, StoreError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> Result<i32, StoreError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, StoreError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64, StoreError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn sha(&mut self) -> Result<[u8; 20], StoreError> {
        Ok(self.take(20)?.try_into().unwrap())
    }

    fn guid(&mut self) -> Result<Guid, StoreError> {
        Ok(Guid([self.u32()?, self.u32()?, self.u32()?, self.u32()?]))
    }

    fn fstring(&mut self) -> Result<String, StoreError> {
        let len = self.i32()?;
        if len > 0 {
            let bytes = self.take(len as usize)?;
            Ok(String::from_utf8_lossy(&bytes[..bytes.len() - 1]).into_owned())
        } else if len < 0 {
            let n = (len.unsigned_abs() as usize).checked_mul(2).ok_or_else(|| corrupt("bad string"))?;
            let bytes = self.take(n)?;
            let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            Ok(String::from_utf16_lossy(&units[..units.len().saturating_sub(1)]))
        } else {
            Ok(String::new())
        }
    }

    /// Guards against absurd counts in a damaged manifest before allocating.
    fn count(&mut self, min_item_bytes: usize) -> Result<usize, StoreError> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_item_bytes) > self.buf.len() - self.pos {
            return Err(corrupt("manifest count is out of range"));
        }
        Ok(n)
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data).read_to_end(&mut out).map_err(|e| corrupt(format!("bad zlib data: {e}")))?;
    Ok(out)
}

/// Parses a manifest, JSON (starts with `{`) or binary.
pub fn parse(bytes: &[u8]) -> Result<Manifest, StoreError> {
    if bytes.first() == Some(&b'{') {
        parse_json(bytes)
    } else {
        parse_binary(bytes)
    }
}

fn parse_binary(bytes: &[u8]) -> Result<Manifest, StoreError> {
    let mut r = Reader::new(bytes);
    if r.u32()? != MANIFEST_MAGIC {
        return Err(corrupt("not an Epic manifest"));
    }
    let header_size = r.u32()? as usize;
    let _size_uncompressed = r.u32()?;
    let _size_compressed = r.u32()?;
    let sha = r.sha()?;
    let stored_as = r.u8()?;
    let version = r.u32()?;
    if stored_as & 2 != 0 {
        return Err(corrupt("encrypted manifests are not supported yet"));
    }
    r.seek(header_size)?;
    let rest = &bytes[r.pos..];
    let body = if stored_as & 1 != 0 { inflate(rest)? } else { rest.to_vec() };
    let actual: [u8; 20] = sha1::Sha1::digest(&body).into();
    if actual != sha {
        return Err(corrupt("manifest hash does not match"));
    }

    let mut r = Reader::new(&body);
    // ManifestMeta
    let meta_start = r.pos;
    let meta_size = r.u32()? as usize;
    let data_version = r.u8()?;
    let _feature_level = r.u32()?;
    let _is_file_data = r.u8()?;
    let _app_id = r.u32()?;
    let app_name = r.fstring()?;
    let build_version = r.fstring()?;
    let launch_exe = r.fstring()?;
    let launch_command = r.fstring()?;
    let n = r.count(4)?;
    for _ in 0..n {
        r.fstring()?;
    }
    let prereq_name = r.fstring()?;
    let prereq_path = r.fstring()?;
    let _prereq_args = r.fstring()?;
    if data_version >= 1 {
        r.fstring()?;
    }
    if data_version >= 2 {
        r.fstring()?;
        r.fstring()?;
    }
    r.seek(meta_start + meta_size)?;

    // Chunk data list (column-major)
    let cdl_start = r.pos;
    let cdl_size = r.u32()? as usize;
    let cdl_version = r.u8()?;
    let n = r.count(16)?;
    let guids = (0..n).map(|_| r.guid()).collect::<Result<Vec<_>, _>>()?;
    let hashes = (0..n).map(|_| r.u64()).collect::<Result<Vec<_>, _>>()?;
    let shas = (0..n).map(|_| r.sha()).collect::<Result<Vec<_>, _>>()?;
    let groups = (0..n).map(|_| r.u8()).collect::<Result<Vec<_>, _>>()?;
    let windows = (0..n).map(|_| r.u32()).collect::<Result<Vec<_>, _>>()?;
    let sizes = (0..n).map(|_| r.i64()).collect::<Result<Vec<_>, _>>()?;
    let _ = cdl_version; // v>=22 extra columns are skipped by seeking past the section
    r.seek(cdl_start + cdl_size)?;
    let chunks: HashMap<Guid, ChunkInfo> = (0..n)
        .map(|i| {
            (
                guids[i],
                ChunkInfo {
                    guid: guids[i],
                    hash: hashes[i],
                    sha1: shas[i],
                    group: groups[i],
                    window_size: windows[i],
                    file_size: sizes[i],
                },
            )
        })
        .collect();

    // File manifest list (column-major)
    let fml_start = r.pos;
    let fml_size = r.u32()? as usize;
    let _fml_version = r.u8()?;
    let n = r.count(4)?;
    let names = (0..n).map(|_| r.fstring()).collect::<Result<Vec<_>, _>>()?;
    for _ in 0..n {
        r.fstring()?; // symlink target
    }
    let file_shas = (0..n).map(|_| r.sha()).collect::<Result<Vec<_>, _>>()?;
    for _ in 0..n {
        r.u8()?; // flags
    }
    for _ in 0..n {
        let tags = r.count(4)?;
        for _ in 0..tags {
            r.fstring()?;
        }
    }
    let mut files = Vec::with_capacity(n);
    for i in 0..n {
        let parts_n = r.count(28)?;
        let mut parts = Vec::with_capacity(parts_n);
        for _ in 0..parts_n {
            let part_start = r.pos;
            let part_size = r.u32()? as usize;
            let guid = r.guid()?;
            let offset = r.u32()?;
            let size = r.u32()?;
            r.seek(part_start + part_size.max(28))?;
            if !chunks.contains_key(&guid) {
                return Err(corrupt(format!("{} uses an unknown chunk", names[i])));
            }
            parts.push(ChunkPart { guid, offset, size });
        }
        files.push(FileEntry {
            path: names[i].clone(),
            sha1: file_shas[i],
            size: parts.iter().map(|p| p.size as u64).sum(),
            parts,
        });
    }
    r.seek(fml_start + fml_size)?;

    Ok(Manifest {
        version,
        app_name,
        build_version,
        launch_exe,
        launch_command,
        prereq_name: Some(prereq_name).filter(|s| !s.is_empty()),
        prereq_path: Some(prereq_path).filter(|s| !s.is_empty()),
        files,
        chunks,
    })
}

/// JSON manifests store numbers as "blobs": every 3 decimal digits is one byte, little-endian.
fn blob_bytes(s: &str) -> Result<Vec<u8>, StoreError> {
    if s.len() % 3 != 0 {
        return Err(corrupt("bad number in JSON manifest"));
    }
    s.as_bytes()
        .chunks(3)
        .map(|c| {
            std::str::from_utf8(c)
                .ok()
                .and_then(|d| d.parse::<u16>().ok())
                .filter(|&v| v <= 255)
                .map(|v| v as u8)
                .ok_or_else(|| corrupt("bad number in JSON manifest"))
        })
        .collect()
}

fn blob_num(s: &str) -> Result<u64, StoreError> {
    let bytes = blob_bytes(s)?;
    Ok(bytes.iter().take(8).enumerate().fold(0u64, |n, (i, b)| n | ((*b as u64) << (8 * i))))
}

fn json_guid(s: &str) -> Result<Guid, StoreError> {
    let b = hex::decode(s).map_err(|_| corrupt("bad GUID in JSON manifest"))?;
    if b.len() != 16 {
        return Err(corrupt("bad GUID in JSON manifest"));
    }
    let w = |i: usize| u32::from_be_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
    Ok(Guid([w(0), w(1), w(2), w(3)]))
}

fn parse_json(bytes: &[u8]) -> Result<Manifest, StoreError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(format!("bad JSON manifest: {e}")))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let version = blob_num(v.get("ManifestFileVersion").and_then(Value::as_str).unwrap_or("013000000000"))? as u32;

    let empty = serde_json::Map::new();
    let map = |k: &str| v.get(k).and_then(Value::as_object).unwrap_or(&empty).clone();
    let (hashes, shas, groups, sizes) =
        (map("ChunkHashList"), map("ChunkShaList"), map("DataGroupList"), map("ChunkFilesizeList"));
    let mut chunks = HashMap::new();
    for (gs, h) in &hashes {
        let guid = json_guid(gs)?;
        let sha1 = shas
            .get(gs)
            .and_then(Value::as_str)
            .and_then(|x| hex::decode(x).ok())
            .and_then(|b| <[u8; 20]>::try_from(b).ok())
            .unwrap_or([0; 20]);
        chunks.insert(
            guid,
            ChunkInfo {
                guid,
                hash: blob_num(h.as_str().unwrap_or("000"))?,
                sha1,
                group: blob_num(groups.get(gs).and_then(Value::as_str).unwrap_or("000"))? as u8,
                window_size: 1024 * 1024,
                file_size: blob_num(sizes.get(gs).and_then(Value::as_str).unwrap_or("000"))? as i64,
            },
        );
    }

    let mut files = Vec::new();
    for f in v.get("FileManifestList").and_then(Value::as_array).cloned().unwrap_or_default() {
        let path = f.get("Filename").and_then(Value::as_str).unwrap_or("").to_string();
        let mut sha1 = [0u8; 20];
        let hb = blob_bytes(f.get("FileHash").and_then(Value::as_str).unwrap_or(""))?;
        for (i, b) in hb.iter().take(20).enumerate() {
            sha1[i] = *b;
        }
        let mut parts = Vec::new();
        for p in f.get("FileChunkParts").and_then(Value::as_array).cloned().unwrap_or_default() {
            let guid = json_guid(p.get("Guid").and_then(Value::as_str).unwrap_or(""))?;
            if !chunks.contains_key(&guid) {
                return Err(corrupt(format!("{path} uses an unknown chunk")));
            }
            parts.push(ChunkPart {
                guid,
                offset: blob_num(p.get("Offset").and_then(Value::as_str).unwrap_or("000"))? as u32,
                size: blob_num(p.get("Size").and_then(Value::as_str).unwrap_or("000"))? as u32,
            });
        }
        files.push(FileEntry { size: parts.iter().map(|p| p.size as u64).sum(), path, sha1, parts });
    }

    Ok(Manifest {
        version,
        app_name: s("AppNameString"),
        build_version: s("BuildVersionString"),
        launch_exe: s("LaunchExeString"),
        launch_command: s("LaunchCommand"),
        prereq_name: Some(s("PrereqName")).filter(|x| !x.is_empty()),
        prereq_path: Some(s("PrereqPath")).filter(|x| !x.is_empty()),
        files,
        chunks,
    })
}

fn chunk_dir(version: u32) -> &'static str {
    match version {
        v if v >= 22 => "ChunksV5",
        v if v >= 15 => "ChunksV4",
        v if v >= 6 => "ChunksV3",
        v if v >= 3 => "ChunksV2",
        _ => "Chunks",
    }
}

/// Path of a chunk below the CDN base URL.
pub fn chunk_path(version: u32, c: &ChunkInfo) -> String {
    if version >= 22 {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let guid_bytes: Vec<u8> = c.guid.0.iter().flat_map(|x| x.to_le_bytes()).collect();
        return format!(
            "{}/plain/{:02}/{}_{}.chunk",
            chunk_dir(version),
            c.group,
            b64(&c.hash.to_le_bytes()),
            b64(&guid_bytes)
        );
    }
    format!("{}/{:02}/{:016X}_{}.chunk", chunk_dir(version), c.group, c.hash, c.guid.hex())
}

/// Returns a chunk file's uncompressed data.
pub fn decode_chunk(file: &[u8]) -> Result<Vec<u8>, StoreError> {
    let mut r = Reader::new(file);
    if r.u32()? != CHUNK_MAGIC {
        return Err(corrupt("not an Epic chunk"));
    }
    let _header_version = r.u32()?;
    let header_size = r.u32()? as usize;
    let _compressed_size = r.u32()?;
    let _guid = r.guid()?;
    let _hash = r.u64()?;
    let stored_as = r.u8()?;
    if stored_as & 2 != 0 {
        return Err(corrupt("encrypted chunks are not supported yet"));
    }
    r.seek(header_size)?;
    let data = &file[r.pos..];
    if stored_as & 1 != 0 { inflate(data) } else { Ok(data.to_vec()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epic::testkit;

    fn sample() -> (testkit::Built, Vec<(&'static str, Vec<u8>)>) {
        let files = vec![
            ("Game.exe", (0..3000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()),
            ("Data/Pak/data0.pak", vec![7u8; 1500]),
            ("Data/Ünïcødé.txt", b"hello".to_vec()),
            ("empty.cfg", vec![]),
        ];
        (testkit::build("1.2.3-CL-100", &files, "VC++ 2019 Redist"), files)
    }

    #[test]
    fn parses_binary_manifest_meta_and_files() {
        let (b, files) = sample();
        let m = parse(&b.manifest).unwrap();
        assert_eq!(m.build_version, "1.2.3-CL-100");
        assert_eq!(m.version, 18);
        assert_eq!(m.files.len(), 4);
        assert_eq!(m.files[0].path, "Game.exe");
        assert_eq!(m.files[0].size, 3000);
        let sha: [u8; 20] = sha1::Sha1::digest(&files[0].1).into();
        assert_eq!(m.files[0].sha1, sha);
        assert_eq!(m.files[0].parts.len(), 3);
        assert_eq!(m.files[2].path, "Data/Ünïcødé.txt");
        assert_eq!(m.files[3].size, 0);
        assert_eq!(m.chunks.len(), b.chunks.len());
        assert_eq!(m.prereq_name.as_deref(), Some("VC++ 2019 Redist"));
        assert_eq!(m.total_size(), 3000 + 1500 + 5);
        assert_eq!(m.launch_exe, "Game.exe");
        assert_eq!(m.launch_command, "-fromtest");
    }

    #[test]
    fn rejects_a_bad_magic_and_a_bad_hash() {
        let (b, _) = sample();
        let mut bad = b.manifest.clone();
        bad[0] = 0;
        assert!(matches!(parse(&bad), Err(StoreError::Corrupt(_))));
        let mut bad = b.manifest.clone();
        bad[20] ^= 0xFF; // inside the stored SHA-1
        assert!(matches!(parse(&bad), Err(StoreError::Corrupt(_))));
        assert!(matches!(parse(&b.manifest[..30]), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn chunk_path_matches_legendary_layout_for_v18() {
        let c = ChunkInfo {
            guid: Guid([0x1, 0x2, 0xAB, 0xFFFF_FFFF]),
            hash: 0x0123_4567_89AB_CDEF,
            sha1: [0; 20],
            group: 7,
            window_size: 1024,
            file_size: 10,
        };
        assert_eq!(chunk_path(18, &c), "ChunksV4/07/0123456789ABCDEF_0000000100000002000000ABFFFFFFFF.chunk");
        assert_eq!(chunk_path(12, &c).split('/').next(), Some("ChunksV3"));
        assert_eq!(chunk_path(3, &c).split('/').next(), Some("ChunksV2"));
        assert_eq!(chunk_path(2, &c).split('/').next(), Some("Chunks"));
    }

    #[test]
    fn decodes_chunk_files_compressed_or_not() {
        let data = b"some chunk data, repeated repeated repeated".to_vec();
        for compress in [true, false] {
            let file = testkit::chunk_file(Guid([1, 2, 3, 4]), &data, compress);
            assert_eq!(decode_chunk(&file).unwrap(), data);
        }
        let mut bad = testkit::chunk_file(Guid([1, 2, 3, 4]), &data, false);
        bad[0] = 0;
        assert!(matches!(decode_chunk(&bad), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn parses_json_manifest() {
        // 3-digit little-endian "blob" numbers: 018000000000 = 18, 005000000000 = 5.
        let json = r#"{
            "ManifestFileVersion": "013000000000",
            "bIsFileData": false,
            "AppID": "000000000000",
            "AppNameString": "Test",
            "BuildVersionString": "2.0",
            "LaunchExeString": "Game.exe",
            "LaunchCommand": "",
            "PrereqIds": [],
            "PrereqName": "",
            "PrereqPath": "",
            "PrereqArgs": "",
            "FileManifestList": [
                {"Filename": "a.txt", "FileHash": "104101108108111000000000000000000000000000000000000000000000",
                 "FileChunkParts": [{"Guid": "0000000100000002000000030000000A", "Offset": "000000000000", "Size": "005000000000"}]}
            ],
            "ChunkHashList": {"0000000100000002000000030000000A": "001000000000000000000000"},
            "ChunkShaList": {"0000000100000002000000030000000A": "0000000000000000000000000000000000000000"},
            "DataGroupList": {"0000000100000002000000030000000A": "042"},
            "ChunkFilesizeList": {"0000000100000002000000030000000A": "100000000000000000000000"},
            "CustomFields": {}
        }"#;
        let m = parse(json.as_bytes()).unwrap();
        assert_eq!(m.version, 13);
        assert_eq!(m.build_version, "2.0");
        assert_eq!(m.launch_exe, "Game.exe");
        assert_eq!(m.launch_command, "");
        assert_eq!(m.files[0].path, "a.txt");
        assert_eq!(m.files[0].size, 5);
        assert_eq!(&m.files[0].sha1[..5], b"hello");
        let g = Guid([1, 2, 3, 10]);
        assert_eq!(m.files[0].parts[0].guid, g);
        assert_eq!(m.chunks[&g].group, 42);
        assert_eq!(m.chunks[&g].hash, 1);
        assert_eq!(m.chunks[&g].file_size, 100);
    }
}
