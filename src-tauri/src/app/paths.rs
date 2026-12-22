use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub data: PathBuf,
    pub db: PathBuf,
    pub art_cache: PathBuf,
    pub logs: PathBuf,
}

impl AppPaths {
    /// `base` is `%LOCALAPPDATA%`. Creates the WGL folders under it.
    pub fn from_local_app_data(base: &Path) -> std::io::Result<AppPaths> {
        let data = base.join("WGL");
        let p = AppPaths {
            db: data.join("wgl.db"),
            art_cache: data.join("cache").join("art"),
            logs: data.join("logs"),
            data,
        };
        std::fs::create_dir_all(&p.art_cache)?;
        std::fs::create_dir_all(&p.logs)?;
        Ok(p)
    }

    pub fn from_env() -> std::io::Result<AppPaths> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "LOCALAPPDATA not set"))?;
        Self::from_local_app_data(&base)
    }
}

pub fn default_install_root() -> PathBuf {
    PathBuf::from(r"C:\Games\WGL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_local_app_data_creates_dirs_under_wgl() {
        let base = tempfile::tempdir().unwrap();
        let p = AppPaths::from_local_app_data(base.path()).unwrap();
        assert_eq!(p.data, base.path().join("WGL"));
        assert_eq!(p.db, base.path().join("WGL").join("wgl.db"));
        assert!(p.art_cache.ends_with(r"cache\art"));
        assert!(p.art_cache.is_dir());
        assert!(p.logs.is_dir());
    }

    #[test]
    fn default_install_root_is_c_games_wgl() {
        assert_eq!(default_install_root(), std::path::PathBuf::from(r"C:\Games\WGL"));
    }
}
