//! GOG launch: the play tasks in `goggame-<productId>.info`. No sign-in or DRM is involved.

use std::path::Path;

use crate::store::{LaunchSpec, StoreError};

/// Builds the launch command from the contents of a `goggame-<id>.info` file.
pub fn spec_from_info(dir: &Path, info_json: &str) -> Result<LaunchSpec, StoreError> {
    let info: serde_json::Value = serde_json::from_str(info_json)
        .map_err(|_| StoreError::Other("The game's launch information is unreadable. Try Verify.".into()))?;
    let tasks: Vec<&serde_json::Value> = info["playTasks"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let is_file = |t: &&serde_json::Value| t["type"].as_str() == Some("FileTask") && t["path"].is_string();
    let task = tasks
        .iter()
        .copied()
        .find(|t| is_file(t) && t["isPrimary"].as_bool() == Some(true))
        .or_else(|| tasks.iter().copied().find(is_file))
        .ok_or_else(|| StoreError::Other("This game can't be started directly".into()))?;

    let exe = crate::install::paths::safe_join(dir, task["path"].as_str().unwrap_or_default())?;
    let cwd = match task["workingDir"].as_str().filter(|s| !s.is_empty()) {
        Some(w) => crate::install::paths::safe_join(dir, w)?,
        None => exe.parent().map(Path::to_path_buf).unwrap_or_else(|| dir.to_path_buf()),
    };
    if !exe.is_file() {
        return Err(StoreError::Other("Game files are missing. Try Verify.".into()));
    }
    let args = match &task["arguments"] {
        serde_json::Value::String(s) => crate::install::split_command(s),
        serde_json::Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        _ => Vec::new(),
    };
    Ok(LaunchSpec { exe, args, cwd })
}

/// Reads the install's `goggame-<product_id>.info` (the base game's, else the only one present).
pub fn read_info(dir: &Path, product_id: &str) -> Result<String, StoreError> {
    let missing = || StoreError::Other("Game files are missing. Try Verify.".into());
    let own = dir.join(format!("goggame-{product_id}.info"));
    if own.is_file() {
        return std::fs::read_to_string(own).map_err(crate::install::io_err);
    }
    let found: Vec<_> = std::fs::read_dir(dir)
        .map_err(|_| missing())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
            n.starts_with("goggame-") && n.ends_with(".info")
        })
        .collect();
    // Only a lone info file is safe to assume; several could be DLC or expansions.
    match found.as_slice() {
        [only] => std::fs::read_to_string(only).map_err(crate::install::io_err),
        _ => Err(missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        for f in ["main.exe", "alt.exe", "bin/game.exe"] {
            std::fs::write(tmp.path().join(f), b"x").unwrap();
        }
        tmp
    }

    #[test]
    fn the_primary_task_is_chosen_over_a_non_primary() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[
            {"type":"FileTask","path":"alt.exe"},
            {"type":"FileTask","isPrimary":true,"path":"main.exe"}]}"#;
        let spec = spec_from_info(tmp.path(), info).unwrap();
        assert_eq!(spec.exe, tmp.path().join("main.exe"));
        assert_eq!(spec.cwd, tmp.path());
        assert!(spec.args.is_empty());
    }

    #[test]
    fn without_a_primary_the_first_file_task_is_used() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[
            {"type":"URLTask","link":"http://x"},
            {"type":"FileTask","path":"alt.exe"}]}"#;
        assert_eq!(spec_from_info(tmp.path(), info).unwrap().exe, tmp.path().join("alt.exe"));
    }

    #[test]
    fn an_arguments_string_is_split_with_quotes_kept() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"main.exe","arguments":"-windowed \"-map=My Map\""}]}"#;
        assert_eq!(spec_from_info(tmp.path(), info).unwrap().args, vec!["-windowed", "-map=My Map"]);
    }

    #[test]
    fn an_arguments_array_is_kept_as_is() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"main.exe","arguments":["-a","b c"]}]}"#;
        assert_eq!(spec_from_info(tmp.path(), info).unwrap().args, vec!["-a", "b c"]);
    }

    #[test]
    fn the_working_dir_is_honoured_and_defaults_to_the_exe_folder() {
        let tmp = game_dir();
        let with = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"main.exe","workingDir":"bin"}]}"#;
        assert_eq!(spec_from_info(tmp.path(), with).unwrap().cwd, tmp.path().join("bin"));
        let without = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"bin\\game.exe"}]}"#;
        let spec = spec_from_info(tmp.path(), without).unwrap();
        assert_eq!(spec.exe, tmp.path().join("bin").join("game.exe"));
        assert_eq!(spec.cwd, tmp.path().join("bin"));
    }

    #[test]
    fn a_url_task_only_game_cannot_be_started_directly() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[{"type":"URLTask","isPrimary":true,"link":"http://x"}]}"#;
        let err = spec_from_info(tmp.path(), info).unwrap_err();
        assert_eq!(err, StoreError::Other("This game can't be started directly".into()));
    }

    #[test]
    fn a_missing_exe_says_to_verify() {
        let tmp = game_dir();
        let info = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"gone.exe"}]}"#;
        let err = spec_from_info(tmp.path(), info).unwrap_err();
        assert_eq!(err, StoreError::Other("Game files are missing. Try Verify.".into()));
    }

    const FILE_INFO: &str = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"main.exe"}]}"#;
    const DLC_INFO: &str = r#"{"playTasks":[]}"#;
    const MISSING: &str = "Game files are missing. Try Verify.";

    #[test]
    fn a_missing_base_info_among_several_says_to_verify() {
        let tmp = game_dir();
        std::fs::write(tmp.path().join("goggame-0.info"), DLC_INFO).unwrap();
        std::fs::write(tmp.path().join("goggame-2.info"), FILE_INFO).unwrap();
        assert_eq!(read_info(tmp.path(), "1").unwrap_err(), StoreError::Other(MISSING.into()));
    }

    #[test]
    fn a_lone_info_file_is_used_when_the_base_one_is_missing() {
        let tmp = game_dir();
        std::fs::write(tmp.path().join("goggame-9.info"), FILE_INFO).unwrap();
        assert_eq!(read_info(tmp.path(), "1").unwrap(), FILE_INFO);
    }

    #[test]
    fn the_base_info_is_used_alongside_others() {
        let tmp = game_dir();
        std::fs::write(tmp.path().join("goggame-0.info"), DLC_INFO).unwrap();
        std::fs::write(tmp.path().join("goggame-1.info"), FILE_INFO).unwrap();
        assert_eq!(read_info(tmp.path(), "1").unwrap(), FILE_INFO);
    }

    #[test]
    fn a_path_escaping_the_install_folder_is_refused() {
        let tmp = game_dir();
        let exe = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"..\\evil.exe"}]}"#;
        assert!(matches!(spec_from_info(tmp.path(), exe).unwrap_err(), StoreError::Corrupt(_)));
        let cwd = r#"{"playTasks":[{"type":"FileTask","isPrimary":true,"path":"main.exe","workingDir":"../.."}]}"#;
        assert!(matches!(spec_from_info(tmp.path(), cwd).unwrap_err(), StoreError::Corrupt(_)));
    }
}
