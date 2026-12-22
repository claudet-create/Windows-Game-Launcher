use std::path::Path;

pub trait FreeSpace: Send + Sync {
    fn available(&self, path: &Path) -> u64;
}

pub struct RealFreeSpace;

impl FreeSpace for RealFreeSpace {
    /// Free bytes on the volume holding `path`, found via its nearest existing ancestor.
    /// Returns `u64::MAX` when it can't be determined, so a failed check never blocks a download.
    fn available(&self, path: &Path) -> u64 {
        let mut p = Some(path);
        while let Some(cur) = p {
            if cur.exists() {
                return fs4::available_space(cur).unwrap_or(u64::MAX);
            }
            p = cur.parent();
        }
        u64::MAX
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_free_space_uses_nearest_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not").join("yet").join("created [x]");
        assert!(RealFreeSpace.available(&missing) > 0);
    }
}
