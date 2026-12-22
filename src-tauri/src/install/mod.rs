//! Download-safety pieces shared by the store engines: safe paths, `.wgl-part` names, the resume
//! journal and the chunk cache.

pub mod archive;
pub mod cache;
pub mod engine;
pub mod journal;
pub mod paths;

use crate::downloads::RateLimiter;
use crate::store::StoreError;

/// Most decoded chunk data kept in memory while installing (Legendary uses about the same).
pub const DEFAULT_CACHE_CAP: usize = 1 << 30;

/// What an install engine needs from the rest of the app.
pub struct EngineEnv<'a> {
    pub limiter: &'a RateLimiter,
    pub free_space: &'a dyn crate::downloads::disk::FreeSpace,
    pub cache_cap: usize,
}

pub fn io_err(e: std::io::Error) -> StoreError {
    // ERROR_HANDLE_DISK_FULL = 39, ERROR_DISK_FULL = 112
    if e.kind() == std::io::ErrorKind::StorageFull || matches!(e.raw_os_error(), Some(39) | Some(112)) {
        StoreError::DiskFull
    } else {
        StoreError::Other(e.to_string())
    }
}

/// Splits a launch command on whitespace, keeping `"quoted parts"` together.
pub fn split_command(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut has = false;
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                has = true;
            }
            c if c.is_whitespace() && !quoted => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::install::{io_err, split_command};
    use crate::store::StoreError;

    #[test]
    fn split_command_keeps_quoted_parts_together() {
        assert_eq!(split_command("  a  \"b c\" d"), vec!["a", "b c", "d"]);
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn disk_full_io_errors_map_to_disk_full() {
        assert_eq!(io_err(std::io::Error::from_raw_os_error(112)), StoreError::DiskFull);
        assert_eq!(io_err(std::io::Error::from(std::io::ErrorKind::StorageFull)), StoreError::DiskFull);
        assert!(matches!(io_err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)), StoreError::Other(_)));
    }
}
