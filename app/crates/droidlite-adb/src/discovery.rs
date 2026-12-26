use std::ffi::OsStr;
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
    let android_home = std::env::var_os("ANDROID_HOME").map(PathBuf::from);
    let android_sdk_root = std::env::var_os("ANDROID_SDK_ROOT").map(PathBuf::from);
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    find_adb_binary_with_sdk(
        path_var.as_deref(),
        android_home.as_deref(),
        android_sdk_root.as_deref(),
        local_app_data.as_deref(),
        exe_dir.as_deref(),
        bundled_dir,
    )
}

pub fn find_adb_binary_with_sdk(
    path_var: Option<&OsStr>,
    android_home: Option<&Path>,
    android_sdk_root: Option<&Path>,
    local_app_data: Option<&Path>,
    exe_dir: Option<&Path>,
    bundled_dir: Option<&Path>,
) -> Result<PathBuf, AdbError> {
    let name = adb_binary_name();
    // Prefer the Android SDK platform-tools adb so DroidLite shares the exact adb server
    // that `flutter devices` queries on Windows and Linux.
    if let Some(root) = android_home {
        let candidate = root.join("platform-tools").join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(root) = android_sdk_root {
        let candidate = root.join("platform-tools").join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(local) = local_app_data {
        let candidate = local.join("Android").join("Sdk").join("platform-tools").join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(raw) = path_var {
        for dir in std::env::split_paths(raw) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(exe) = exe_dir {
        for candidate in [
            exe.join("platform-tools").join(name),
            exe.join(name),
            exe.join("tools").join(name),
        ] {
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

pub fn find_adb_binary_in(
    path_var: Option<&OsStr>,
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
