//! Test-only writer for Epic binary manifests (v18) and chunk files, following the layout in
//! docs/reference/epic-api.md, so engine tests run against realistic data.

use std::collections::HashMap;
use std::io::Write;

use sha1::{Digest, Sha1};

use super::manifest::Guid;

pub const CHUNK_WINDOW: usize = 1024;

pub struct Built {
    pub manifest: Vec<u8>,
    pub chunks: HashMap<Guid, Vec<u8>>,
}

fn fstring(out: &mut Vec<u8>, s: &str) {
    if s.is_empty() {
        out.extend(0i32.to_le_bytes());
    } else if s.is_ascii() {
        out.extend(((s.len() + 1) as i32).to_le_bytes());
        out.extend(s.as_bytes());
        out.push(0);
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        out.extend((-((units.len() + 1) as i32)).to_le_bytes());
        for u in units {
            out.extend(u.to_le_bytes());
        }
        out.extend([0u8, 0]);
    }
}

fn section(out: &mut Vec<u8>, version: u8, body: &[u8], count: Option<u32>) {
    // size (u32, includes itself) + version + [count] + body
    let extra = if count.is_some() { 4 } else { 0 };
    out.extend(((4 + 1 + extra + body.len()) as u32).to_le_bytes());
    out.push(version);
    if let Some(c) = count {
        out.extend(c.to_le_bytes());
    }
    out.extend(body);
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

pub fn chunk_file(guid: Guid, data: &[u8], compress: bool) -> Vec<u8> {
    let stored = if compress { zlib(data) } else { data.to_vec() };
    let mut h = Vec::new();
    h.extend(0xB1FE3AA2u32.to_le_bytes());
    h.extend(3u32.to_le_bytes()); // header_version
    h.extend(66u32.to_le_bytes()); // header_size
    h.extend((stored.len() as u32).to_le_bytes());
    for g in guid.0 {
        h.extend(g.to_le_bytes());
    }
    h.extend(0u64.to_le_bytes()); // rolling hash (unused by us)
    h.push(if compress { 1 } else { 0 });
    h.extend(Sha1::digest(data)); // sha
    h.push(2); // hash_type: sha
    h.extend((data.len() as u32).to_le_bytes());
    assert_eq!(h.len(), 66);
    h.extend(stored);
    h
}

/// Builds a manifest for `files` (path, contents). Each file is split into its own chunks.
pub fn build(build_version: &str, files: &[(&str, Vec<u8>)], prereq_name: &str) -> Built {
    let mut chunks = HashMap::new();
    let mut chunk_list: Vec<(Guid, [u8; 20], u32, i64)> = Vec::new();
    let mut file_parts: Vec<Vec<(Guid, u32, u32)>> = Vec::new();
    let mut n = 1u32;
    for (fi, (_, data)) in files.iter().enumerate() {
        let mut parts = Vec::new();
        for (ci, piece) in data.chunks(CHUNK_WINDOW).enumerate() {
            let guid = Guid([n, fi as u32, ci as u32, 0xABCD]);
            n += 1;
            let file = chunk_file(guid, piece, ci % 2 == 0);
            chunk_list.push((guid, Sha1::digest(piece).into(), piece.len() as u32, file.len() as i64));
            chunks.insert(guid, file);
            parts.push((guid, 0u32, piece.len() as u32));
        }
        file_parts.push(parts);
    }

    // Meta
    let mut meta_body = Vec::new();
    meta_body.extend(0u32.to_le_bytes()); // feature_level
    meta_body.push(0); // is_file_data
    meta_body.extend(1u32.to_le_bytes()); // app_id
    fstring(&mut meta_body, "TestApp");
    fstring(&mut meta_body, build_version);
    fstring(&mut meta_body, "Game.exe");
    fstring(&mut meta_body, "-fromtest");
    if prereq_name.is_empty() {
        meta_body.extend(0u32.to_le_bytes());
    } else {
        meta_body.extend(1u32.to_le_bytes());
        fstring(&mut meta_body, "prereq-1");
    }
    fstring(&mut meta_body, prereq_name);
    fstring(&mut meta_body, if prereq_name.is_empty() { "" } else { "Redist/vc_redist.x64.exe" });
    fstring(&mut meta_body, "");
    let mut body = Vec::new();
    section(&mut body, 0, &meta_body, None);

    // CDL
    let mut cdl = Vec::new();
    for (g, ..) in &chunk_list {
        for x in g.0 {
            cdl.extend(x.to_le_bytes());
        }
    }
    for _ in &chunk_list {
        cdl.extend(0u64.to_le_bytes());
    }
    for (_, sha, ..) in &chunk_list {
        cdl.extend(sha);
    }
    for (g, ..) in &chunk_list {
        cdl.push((g.0[0] % 100) as u8);
    }
    for (_, _, w, _) in &chunk_list {
        cdl.extend(w.to_le_bytes());
    }
    for (_, _, _, fsz) in &chunk_list {
        cdl.extend(fsz.to_le_bytes());
    }
    section(&mut body, 0, &cdl, Some(chunk_list.len() as u32));

    // FML
    let mut fml = Vec::new();
    for (p, _) in files {
        fstring(&mut fml, p);
    }
    for _ in files {
        fstring(&mut fml, "");
    }
    for (_, data) in files {
        fml.extend(Sha1::digest(data));
    }
    for _ in files {
        fml.push(0);
    }
    for _ in files {
        fml.extend(0u32.to_le_bytes());
    }
    for parts in &file_parts {
        fml.extend((parts.len() as u32).to_le_bytes());
        for (g, off, size) in parts {
            fml.extend(28u32.to_le_bytes());
            for x in g.0 {
                fml.extend(x.to_le_bytes());
            }
            fml.extend(off.to_le_bytes());
            fml.extend(size.to_le_bytes());
        }
    }
    section(&mut body, 0, &fml, Some(files.len() as u32));

    // Custom fields (empty)
    section(&mut body, 0, &[], Some(0));

    let compressed = zlib(&body);
    let mut m = Vec::new();
    m.extend(0x44BEC00Cu32.to_le_bytes());
    m.extend(41u32.to_le_bytes());
    m.extend((body.len() as u32).to_le_bytes());
    m.extend((compressed.len() as u32).to_le_bytes());
    m.extend(Sha1::digest(&body));
    m.push(1); // zlib
    m.extend(18u32.to_le_bytes());
    assert_eq!(m.len(), 41);
    m.extend(compressed);
    Built { manifest: m, chunks }
}

/// Serves chunk files from memory and records which chunks were fetched.
pub struct MemChunks {
    pub chunks: HashMap<Guid, Vec<u8>>,
    pub fetched: std::sync::Mutex<Vec<Guid>>,
    pub corrupt: std::sync::Mutex<Option<Guid>>,
}

impl MemChunks {
    pub fn new(chunks: HashMap<Guid, Vec<u8>>) -> Self {
        MemChunks { chunks, fetched: Default::default(), corrupt: Default::default() }
    }
}

#[async_trait::async_trait]
impl super::engine::ChunkSource for MemChunks {
    async fn fetch(
        &self,
        _m: &super::manifest::Manifest,
        chunk: &super::manifest::ChunkInfo,
    ) -> Result<Vec<u8>, crate::store::StoreError> {
        self.fetched.lock().unwrap().push(chunk.guid);
        let mut data = self.chunks.get(&chunk.guid).cloned().ok_or_else(|| crate::store::StoreError::Network("404".into()))?;
        if *self.corrupt.lock().unwrap() == Some(chunk.guid) {
            let last = data.len() - 1;
            data[last] ^= 0xFF;
        }
        Ok(data)
    }
}
