use std::path::{Path, PathBuf};

use crate::AdbError;

fn adb_binary_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "adb.exe"
    } else {
        "adb"
    }
}

pub fn find_adb_binary(bundled_dir: Option<&Path>) -> Result<PathBuf, AdbError> {
    let path_var = std::env::var_os("PATH");
    find_adb_binary_in(path_var.as_deref(), bundled_dir)
}

pub fn find_adb_binary_in(
    path_var: Option<&std::ffi::OsStr>,
    bundled_dir: Option<&Path>,
) -> Result<PathBuf, AdbError> {
    let name = adb_binary_name();
    if let Some(raw) = path_var {
        for dir in std::env::split_paths(raw) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(bundled) = bundled_dir {
        let candidate = bundled.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(AdbError::NotFound)
}
