use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use droidlite_core::{create_qcow2_overlay, AppPaths, InstanceConfig, OsCurlHttpClient, OsOverlayRunner, UpdateHttpClient};
use droidlite_display::find_scrcpy_server_jar;

pub const SCRCPY_SERVER_DOWNLOAD_URL: &str =
    "https://github.com/Genymobile/scrcpy/releases/download/v2.7/scrcpy-server-v2.7";

#[derive(Debug, Clone)]
pub struct SetupSummary {
    pub qemu_path: Option<PathBuf>,
    pub image_path: Option<PathBuf>,
    pub scrcpy_path: Option<PathBuf>,
    pub notes: Vec<String>,
}

pub fn discover_sdk_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(v) = std::env::var_os(var) {
            let p = PathBuf::from(v);
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("HOME")) {
        let p = PathBuf::from(local).join("Android").join("Sdk");
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

pub fn find_base_image(paths: &AppPaths) -> Option<PathBuf> {
    find_base_image_in(&paths.base_dir, &discover_sdk_roots())
}

pub fn find_base_image_in(base_dir: &Path, sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    for name in ["system.img", "system.qcow2"] {
        let local = base_dir.join(name);
        if local.is_file() {
            return Some(local);
        }
    }

    let preferred_apis = ["android-33", "android-34", "android-32", "android-31"];
    for sdk in sdk_roots {
        let sys_imgs = sdk.join("system-images");
        if !sys_imgs.is_dir() {
            continue;
        }
        for api in preferred_apis {
            if let Some(found) = find_x86_64_img_in_api(&sys_imgs.join(api)) {
                return Some(found);
            }
        }
        if let Ok(entries) = fs::read_dir(&sys_imgs) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(found) = find_x86_64_img_in_api(&path) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

fn find_x86_64_img_in_api(api_dir: &Path) -> Option<PathBuf> {
    if !api_dir.is_dir() {
        return None;
    }
    let variants = fs::read_dir(api_dir).ok()?;
    let mut best: Option<PathBuf> = None;
    for variant in variants.flatten() {
        let vpath = variant.path();
        let candidate = vpath.join("x86_64").join("system.img");
        if candidate.is_file() {
            let vname = vpath.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if vname.eq_ignore_ascii_case("default") || vname.eq_ignore_ascii_case("aosp_atd") {
                return Some(candidate);
            }
            if best.is_none() {
                best = Some(candidate);
            }
        }
    }
    best
}

pub fn find_qemu_binary_in(data_root: &Path, sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    let qemu_name = if cfg!(target_os = "windows") {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(qemu_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(qemu_name),
                dir.join("qemu").join(qemu_name),
                dir.join("tools").join("qemu").join(qemu_name),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let data_candidate = data_root.join("tools").join("qemu").join(qemu_name);
    if data_candidate.is_file() {
        return Some(data_candidate);
    }
    for sdk in sdk_roots {
        let platform_dir = if cfg!(target_os = "windows") {
            "windows-x86_64"
        } else {
            "linux-x86_64"
        };
        let sdk_qemu = sdk.join("emulator").join("qemu").join(platform_dir).join(qemu_name);
        if sdk_qemu.is_file() {
            return Some(sdk_qemu);
        }
    }
    if cfg!(target_os = "windows") {
        for win_path in [
            r"C:\Program Files\qemu\qemu-system-x86_64.exe",
            r"C:\Program Files (x86)\qemu\qemu-system-x86_64.exe",
        ] {
            let p = PathBuf::from(win_path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_sdkmanager(sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    let bin = if cfg!(target_os = "windows") {
        "sdkmanager.bat"
    } else {
        "sdkmanager"
    };
    for sdk in sdk_roots {
        let c = sdk.join("cmdline-tools").join("latest").join("bin").join(bin);
        if c.is_file() {
            return Some(c);
        }
    }
    crate::which_in_path_pub(bin)
}

pub fn run_auto_setup(
    paths: &AppPaths,
    on_progress: &mut dyn FnMut(&str),
) -> Result<SetupSummary, String> {
    let tools_dir = paths.data_root.join("tools");
    fs::create_dir_all(&paths.base_dir)
        .map_err(|e| format!("Failed creating {}: {e}", paths.base_dir.display()))?;
    fs::create_dir_all(&paths.instance_dir)
        .map_err(|e| format!("Failed creating {}: {e}", paths.instance_dir.display()))?;
    fs::create_dir_all(&tools_dir)
        .map_err(|e| format!("Failed creating {}: {e}", tools_dir.display()))?;

    let mut notes = Vec::new();
    let sdk_roots = discover_sdk_roots();

    // 1) Download scrcpy-server.jar automatically if absent.
    let mut scrcpy_path = find_scrcpy_server_jar(&paths.data_root);
    if scrcpy_path.is_none() {
        on_progress("Downloading scrcpy-server v2.7...");
        let target = tools_dir.join("scrcpy-server.jar");
        match OsCurlHttpClient.download_file(SCRCPY_SERVER_DOWNLOAD_URL, &target) {
            Ok(()) => {
                notes.push(format!("Downloaded scrcpy-server to {}", target.display()));
                scrcpy_path = Some(target);
            }
            Err(e) => {
                notes.push(format!("Could not download scrcpy-server.jar: {e}"));
            }
        }
    } else {
        notes.push("scrcpy-server.jar already available".to_string());
    }

    // 2) Locate QEMU (and attempt automatic winget install on Windows if absent).
    let mut qemu_path = find_qemu_binary_in(&paths.data_root, &sdk_roots);
    if qemu_path.is_none() && cfg!(target_os = "windows") {
        on_progress("Installing QEMU via winget...");
        match Command::new("winget")
            .args([
                "install",
                "--id",
                "SoftwareFreedomConservancy.QEMU",
                "-e",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ])
            .status()
        {
            Ok(status) if status.success() => {
                qemu_path = find_qemu_binary_in(&paths.data_root, &sdk_roots);
                notes.push("QEMU installed via winget".to_string());
            }
            Ok(status) => {
                notes.push(format!(
                    "winget QEMU install exited with {status}; install QEMU manually from qemu.org"
                ));
            }
            Err(_) => {
                notes.push(
                    "winget not available; install QEMU manually from https://www.qemu.org/download/#windows"
                        .to_string(),
                );
            }
        }
    } else if qemu_path.is_none() {
        notes.push("QEMU missing; install qemu-system-x86 package on Linux".to_string());
    } else {
        notes.push(format!("QEMU ready: {}", qemu_path.as_ref().unwrap().display()));
    }

    // 3) Check for AOSP x86_64 base image (local or Android SDK).
    let image_path = find_base_image_in(&paths.base_dir, &sdk_roots);
    if let Some(ref img) = image_path {
        notes.push(format!("Android image ready: {}", img.display()));
    } else if let Some(sdkm) = find_sdkmanager(&sdk_roots) {
        notes.push(format!(
            "Android image missing. Install with: \"{}\" \"system-images;android-33;default;x86_64\"",
            sdkm.display()
        ));
    } else {
        notes.push(format!(
            "Android 13 x86_64 image missing. Place system.img in {} or install system-images;android-33;default;x86_64 via Android SDK Manager.",
            paths.base_dir.display()
        ));
    }

    // 4) Ensure default config.toml exists and overlay if qemu-img + image exist.
    if !paths.config_path.exists() {
        let cfg = InstanceConfig::default_for(
            paths
                .instance_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("default"),
        );
        let _ = cfg.save(&paths.config_path);
    }
    if let Some(ref img) = image_path {
        if !paths.overlay_path.exists() {
            on_progress("Creating userdata.qcow2 overlay...");
            if create_qcow2_overlay(&OsOverlayRunner, img, &paths.overlay_path, 4).is_ok() {
                notes.push("Created userdata.qcow2 (4 GB sparse)".to_string());
            }
        }
    }

    Ok(SetupSummary {
        qemu_path,
        image_path,
        scrcpy_path,
        notes,
    })
}
