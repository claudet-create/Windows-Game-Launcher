//! Install-folder paths: validated joins, Windows long-path prefixing, `.wgl-part` names.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::store::StoreError;

/// Paths this long or longer get the `\\?\` prefix so Windows' 260-char limit doesn't apply.
const LONG_PATH: usize = 240;

pub fn long_path(p: PathBuf) -> PathBuf {
    let s = p.as_os_str().to_string_lossy();
    if s.len() < LONG_PATH || s.starts_with(r"\\?\") {
        return p;
    }
    let abs = std::path::absolute(&p).unwrap_or(p);
    let s = abs.to_string_lossy().replace('/', "\\");
    if let Some(unc) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc}"))
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

/// Whether `inner` is `outer` or somewhere in it.
pub fn is_within(inner: &str, outer: &str) -> bool {
    let plain = |p: &str| p.trim_start_matches(r"\\?\").replace('/', r"\").trim_end_matches('\\').to_lowercase() + r"\";
    plain(inner).starts_with(&plain(outer))
}

/// Joins a manifest path onto the install folder, refusing anything that could land outside it.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, StoreError> {
    let bad = || StoreError::Corrupt(format!("unsafe path in manifest: {rel:?}"));
    if rel.is_empty() || rel.contains('\0') || rel.contains(':') {
        return Err(bad());
    }
    let norm = rel.replace('\\', "/");
    if norm.starts_with('/') {
        return Err(bad());
    }
    let mut out = root.to_path_buf();
    let mut pushed = 0;
    for seg in norm.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(bad()),
            s => {
                // A single segment must not parse as anything but a normal name.
                let mut comps = Path::new(s).components();
                if !matches!((comps.next(), comps.next()), (Some(Component::Normal(_)), None)) {
                    return Err(bad());
                }
                out.push(s);
                pushed += 1;
            }
        }
    }
    if pushed == 0 {
        return Err(bad());
    }
    Ok(long_path(out))
}

pub fn part_path(final_path: &Path) -> PathBuf {
    let mut s: OsString = final_path.as_os_str().to_owned();
    s.push(".wgl-part");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use crate::install::paths::{part_path, safe_join};
    use crate::store::StoreError;
    use std::path::{Path, PathBuf};

    #[test]
    fn safe_join_rejects_paths_that_escape_the_folder() {
        let root = Path::new(r"C:\Games\WGL\Epic\Hades");
        for bad in [r"..\evil.dll", r"C:\Windows\x", "/abs", "a/../../b", "a/..", "\\\\server\\share\\x", "a\0b", "D:rel"] {
            assert!(matches!(safe_join(root, bad), Err(StoreError::Corrupt(_))), "{bad:?} was accepted");
        }
        assert_eq!(safe_join(root, "Binaries/Win64/game.exe").unwrap(), PathBuf::from(r"C:\Games\WGL\Epic\Hades\Binaries\Win64\game.exe"));
    }

    #[test]
    fn part_path_appends_the_part_suffix() {
        assert_eq!(part_path(Path::new(r"C:\g\a.bin")), PathBuf::from(r"C:\g\a.bin.wgl-part"));
    }
}
