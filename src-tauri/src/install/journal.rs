//! `<dir>\.wgl\journal.json`: which files of the current build are finished, so installs resume.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::io_err;
use crate::store::StoreError;

#[derive(Default, Serialize, Deserialize)]
pub struct Journal {
    pub build: String,
    pub done: HashSet<String>,
    /// Files of an older build to delete once the update finishes.
    #[serde(default)]
    pub remove: Vec<String>,
    /// SHA-1 (hex) of every finished file, so an update can keep unchanged files without
    /// reading them again.
    #[serde(default)]
    pub hashes: HashMap<String, String>,
}

fn journal_path(dir: &Path) -> PathBuf {
    dir.join(".wgl").join("journal.json")
}

pub fn load_journal(dir: &Path) -> Journal {
    std::fs::read(journal_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_journal(dir: &Path, j: &Journal) -> Result<(), StoreError> {
    let path = journal_path(dir);
    std::fs::create_dir_all(path.parent().unwrap()).map_err(io_err)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(j).unwrap()).map_err(io_err)?;
    std::fs::rename(&tmp, &path).map_err(io_err)
}

/// Drops files from the journal so the next install re-checks and re-downloads them.
pub fn forget(dir: &Path, files: &[String]) -> Result<(), StoreError> {
    let mut j = load_journal(dir);
    for f in files {
        j.done.remove(f);
    }
    save_journal(dir, &j)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_journal_loads_empty_and_forget_drops_only_the_named_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(load_journal(tmp.path()).done.is_empty());
        let mut j = Journal { build: "1".into(), ..Default::default() };
        j.done.insert("a".into());
        j.done.insert("b".into());
        save_journal(tmp.path(), &j).unwrap();
        forget(tmp.path(), &["a".to_string()]).unwrap();
        let back = load_journal(tmp.path());
        assert_eq!(back.build, "1");
        assert!(!back.done.contains("a") && back.done.contains("b"));
    }
}
