use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

use droidlite_core::{
    create_qcow2_overlay, AppPaths, CustomOverlayRunner, HostProbe, InstanceConfig,
    SystemHostProbe,
};
use droidlite_display::find_scrcpy_server_jar;

pub const SCRCPY_SERVER_DOWNLOAD_URL: &str =
    "https://github.com/Genymobile/scrcpy/releases/download/v2.7/scrcpy-server-v2.7";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccelDiagnosis {
    Ready,
    NeedsLinuxKvmEnable {
        module: &'static str,
        dev_kvm_exists: bool,
    },
    NeedsWindowsWhpxEnable,
    HardwareUnsupported(String),
}

pub fn diagnose_linux_kvm(
    cpuinfo: &str,
    dev_kvm_exists: bool,
    dev_kvm_rw: bool,
) -> AccelDiagnosis {
    if dev_kvm_rw {
        return AccelDiagnosis::Ready;
    }
    let mut has_vmx = false;
    let mut has_svm = false;
    for line in cpuinfo.lines() {
        if let Some(rest) = line.strip_prefix("flags") {
            for token in rest.split_whitespace() {
                if token == "vmx" {
                    has_vmx = true;
                } else if token == "svm" {
                    has_svm = true;
                }
            }
        }
    }
    if has_vmx {
        AccelDiagnosis::NeedsLinuxKvmEnable {
            module: "kvm_intel",
            dev_kvm_exists,
        }
    } else if has_svm {
        AccelDiagnosis::NeedsLinuxKvmEnable {
            module: "kvm_amd",
            dev_kvm_exists,
        }
    } else {
        AccelDiagnosis::HardwareUnsupported(
            "CPU VT-x/AMD-V not exposed (enable in BIOS/host)".to_string(),
        )
    }
}

pub fn build_linux_kvm_enable_script(module: &str, username: &str) -> Result<String, String> {
    if module != "kvm_intel" && module != "kvm_amd" {
        return Err(format!("Unsupported KVM module '{module}'"));
    }
    if username.is_empty()
        || !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!("Invalid username '{username}'"));
    }
    Ok(format!(
        "modprobe kvm && modprobe {module} && usermod -aG kvm {username} && (setfacl -m u:{username}:rw /dev/kvm 2>/dev/null || (chgrp kvm /dev/kvm && chmod 660 /dev/kvm))"
    ))
}

pub fn try_enable_hardware_accel(on_progress: &mut dyn FnMut(&str)) -> Result<bool, String> {
    let probe = SystemHostProbe;
    if cfg!(target_os = "windows") {
        if probe.has_whpx() {
            on_progress("[OK] WHPX HARDWARE ACCEL READY");
            return Ok(true);
        }
        on_progress("[RUN] REQUESTING ADMIN UAC TO ENABLE WHPX...");
        let ps_cmd = "Start-Process dism -ArgumentList '/Online','/Enable-Feature','/FeatureName:HypervisorPlatform','/All','/NoRestart' -Verb RunAs -Wait";
        match run_command_streaming(
            "powershell",
            &["-NoProfile", "-Command", ps_cmd],
            false,
            on_progress,
        ) {
            Ok(true) => {
                let active = probe.has_whpx();
                if active {
                    on_progress("[OK] WHPX ENABLED & READY");
                } else {
                    on_progress("[OK] WHPX ENABLED - RESTART WINDOWS");
                    on_progress("[NEXT] RESTART PC TO ACTIVATE WHPX");
                }
                Ok(active)
            }
            Ok(false) => {
                on_progress("[WARN] ADMIN UAC CANCELLED OR FAILED");
                on_progress("[NEXT] ENABLE WHPX IN WINDOWS FEATURES");
                Ok(false)
            }
            Err(e) => {
                on_progress(&format!("[WARN] {e}"));
                on_progress("[NEXT] ENABLE WHPX IN WINDOWS FEATURES");
                Ok(false)
            }
        }
    } else {
        let dev_kvm_exists = Path::new("/dev/kvm").exists();
        let dev_kvm_rw = probe.has_kvm();
        let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        match diagnose_linux_kvm(&cpuinfo, dev_kvm_exists, dev_kvm_rw) {
            AccelDiagnosis::Ready => {
                on_progress("[OK] KVM (/DEV/KVM) ALREADY ACTIVE");
                Ok(true)
            }
            AccelDiagnosis::HardwareUnsupported(reason) => {
                on_progress(&format!("[WARN] {reason}"));
                on_progress("[NEXT] ENABLE VT-X/AMD-V IN BIOS OR --ALLOW-SLOW-TCG");
                Ok(false)
            }
            AccelDiagnosis::NeedsLinuxKvmEnable { module, .. } => {
                let user = std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .unwrap_or_default();
                let script = build_linux_kvm_enable_script(module, &user)?;
                on_progress(&format!("[RUN] REQUESTING ROOT (PKEXEC) FOR {module}..."));
                match run_command_streaming("pkexec", &["sh", "-c", &script], false, on_progress) {
                    Ok(true) => {
                        let now_ready = probe.has_kvm();
                        if now_ready {
                            on_progress("[OK] KVM ENABLED & READY");
                        } else {
                            on_progress("[WARN] KVM LOADED - RE-LOGIN REQUIRED");
                            on_progress("[NEXT] LOG OUT & BACK IN FOR /DEV/KVM");
                        }
                        Ok(now_ready)
                    }
                    Ok(false) => {
                        on_progress("[WARN] PKEXEC CANCELLED OR DENIED");
                        on_progress("[NEXT] ENABLE KVM WITH SUDO MODPROBE KVM");
                        Ok(false)
                    }
                    Err(e) => {
                        on_progress(&format!("[WARN] {e}"));
                        on_progress("[NEXT] INSTALL POLKIT OR RUN SUDO MODPROBE KVM");
                        Ok(false)
                    }
                }
            }
            AccelDiagnosis::NeedsWindowsWhpxEnable => Ok(false),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupSummary {
    pub qemu_path: Option<PathBuf>,
    pub image_path: Option<PathBuf>,
    pub scrcpy_path: Option<PathBuf>,
    pub notes: Vec<String>,
}

pub fn sanitize_stream_line(raw: &str) -> Option<String> {
    let segment = raw
        .split('\r')
        .rev()
        .map(strip_ansi_codes)
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())?;
    if segment
        .chars()
        .all(|c| matches!(c, '-' | '\\' | '|' | '/' | '.' | ' '))
    {
        return None;
    }
    Some(segment)
}

pub fn parse_percent_from_line(line: &str) -> Option<u8> {
    // 1) Explicit percentage token (e.g. "47.2%", "### 65%", "100%").
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'%' {
            let mut start = idx;
            while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
                start -= 1;
            }
            if start < idx {
                if let Ok(val) = line[start..idx].parse::<f32>() {
                    if (0.0..=100.0).contains(&val) {
                        return Some(val.round() as u8);
                    }
                }
            }
        }
    }

    // 2) Winget byte-ratio format (e.g. "12.5 MB / 50.0 MB" or "512 KB / 1024 KB").
    if let Some((left, right)) = line.split_once('/') {
        let cur = parse_size_bytes(left.split_whitespace().rev().take(2).collect::<Vec<_>>());
        let tot = parse_size_bytes(right.split_whitespace().take(2).collect::<Vec<_>>());
        if let (Some(c), Some(t)) = (cur, tot) {
            if t > 0.0 && c <= t {
                return Some(((c / t) * 100.0).round().clamp(0.0, 100.0) as u8);
            }
        }
    }

    None
}

fn parse_size_bytes(tokens: Vec<&str>) -> Option<f64> {
    if tokens.len() < 2 {
        return None;
    }
    let (num_str, unit) = if tokens[0]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
    {
        (tokens[0], tokens[1])
    } else {
        (tokens[1], tokens[0])
    };
    let val: f64 = num_str.parse().ok()?;
    let mult = match unit.to_ascii_uppercase().as_str() {
        "B" => 1.0,
        "KB" | "KIB" => 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(val * mult)
}

fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                while let Some(c) = chars.next() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if !ch.is_control() || ch == '\t' {
            out.push(ch);
        }
    }
    out
}

fn read_stream_records<R: Read>(mut reader: R, tx: mpsc::Sender<String>) {
    // Flush immediately on both `\r` and `\n` so curl/winget/sdkmanager stream live percentages.
    let mut chunk = [0u8; 512];
    let mut current = Vec::<u8>::new();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in &chunk[..n] {
                    if byte == b'\r' || byte == b'\n' {
                        if !current.is_empty() {
                            let raw = String::from_utf8_lossy(&current);
                            if let Some(clean) = sanitize_stream_line(&raw) {
                                let _ = tx.send(clean);
                            }
                            current.clear();
                        }
                    } else {
                        current.push(byte);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !current.is_empty() {
        let raw = String::from_utf8_lossy(&current);
        if let Some(clean) = sanitize_stream_line(&raw) {
            let _ = tx.send(clean);
        }
    }
}

fn run_command_streaming(
    program: &str,
    args: &[&str],
    auto_yes_stdin: bool,
    on_line: &mut dyn FnMut(&str),
) -> Result<bool, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if auto_yes_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start {program}: {e}"))?;

    if auto_yes_stdin {
        if let Some(mut stdin) = child.stdin.take() {
            thread::spawn(move || {
                for _ in 0..40 {
                    if stdin.write_all(b"y\n").is_err() {
                        break;
                    }
                }
            });
        }
    }

    let (tx, rx) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        readers.push(thread::spawn(move || read_stream_records(stdout, tx_out)));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        readers.push(thread::spawn(move || read_stream_records(stderr, tx_err)));
    }
    drop(tx);

    for line in rx {
        on_line(&line);
    }
    for handle in readers {
        let _ = handle.join();
    }
    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for {program}: {e}"))?;
    Ok(status.success())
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkImageInfo {
    pub sdk_root: PathBuf,
    pub api_target: String,
    pub sysdir_rel: String,
    pub tag_id: String,
}

pub fn is_android_sdk_internal_qemu(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    norm.contains("emulator/qemu/")
}

pub fn find_sdk_emulator_binary(sdk_roots: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    let bin = if cfg!(target_os = "windows") {
        "emulator.exe"
    } else {
        "emulator"
    };
    for sdk in sdk_roots {
        let candidate = sdk.join("emulator").join(bin);
        if candidate.is_file() {
            return Some((sdk.clone(), candidate));
        }
    }
    None
}

pub fn find_qemu_img_binary(data_root: &Path, sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    let name = if cfg!(target_os = "windows") {
        "qemu-img.exe"
    } else {
        "qemu-img"
    };
    if let Some(qemu) = find_qemu_binary_in(data_root, sdk_roots) {
        if let Some(parent) = qemu.parent() {
            let sibling = parent.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    if let Some(p) = crate::which_in_path_pub(name) {
        if !is_android_sdk_internal_qemu(&p) {
            return Some(p);
        }
    }
    if cfg!(target_os = "windows") {
        for win_path in [
            r"C:\Program Files\qemu\qemu-img.exe",
            r"C:\Program Files (x86)\qemu\qemu-img.exe",
        ] {
            let p = PathBuf::from(win_path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn detect_sdk_image_info(image_path: &Path, sdk_roots: &[PathBuf]) -> Option<SdkImageInfo> {
    let norm_img = image_path.to_string_lossy().replace('\\', "/");
    for sdk in sdk_roots {
        let norm_sdk = sdk.to_string_lossy().replace('\\', "/");
        let prefix = if norm_sdk.ends_with('/') {
            norm_sdk
        } else {
            format!("{norm_sdk}/")
        };
        if let Some(rel) = norm_img.strip_prefix(&prefix) {
            let parts: Vec<&str> = rel.split('/').collect();
            // Expected: system-images/<api>/<tag>/<abi>/system.img
            if parts.len() >= 5 && parts[0].eq_ignore_ascii_case("system-images") {
                let api_target = parts[1].to_string();
                let tag_id = parts[2].to_string();
                let abi = parts[3];
                let sysdir_rel = format!("system-images/{api_target}/{tag_id}/{abi}/");
                return Some(SdkImageInfo {
                    sdk_root: sdk.clone(),
                    api_target,
                    sysdir_rel,
                    tag_id,
                });
            }
        }
    }
    None
}

pub fn find_qemu_binary_in(data_root: &Path, _sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    let qemu_name = if cfg!(target_os = "windows") {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(qemu_name);
            if candidate.is_file() && !is_android_sdk_internal_qemu(&candidate) {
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
                if candidate.is_file() && !is_android_sdk_internal_qemu(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let data_candidate = data_root.join("tools").join("qemu").join(qemu_name);
    if data_candidate.is_file() && !is_android_sdk_internal_qemu(&data_candidate) {
        return Some(data_candidate);
    }
    // NEVER return Android SDK's internal emulator/qemu/qemu-system-x86_64.exe:
    // it requires Qt5GuiAndroidEmu.dll / glib-2-vs11.dll and must be launched via emulator.exe.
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
        let c = sdk
            .join("cmdline-tools")
            .join("latest")
            .join("bin")
            .join(bin);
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

    on_progress(&format!("[DIR] DEFAULT: {}", paths.data_root.display()));

    let mut notes = Vec::new();
    let sdk_roots = discover_sdk_roots();

    // 1) Check / automatically enable hardware acceleration (KVM on Linux, WHPX on Windows).
    on_progress("[1/5] CHECKING / ENABLING KVM/WHPX ACCEL...");
    match try_enable_hardware_accel(on_progress) {
        Ok(true) => notes.push("Hardware acceleration ready".to_string()),
        Ok(false) => notes.push("Hardware acceleration not yet active (see log)".to_string()),
        Err(e) => {
            on_progress(&format!("[WARN] {e}"));
            notes.push(format!("Accel check error: {e}"));
        }
    }

    // 2) Download scrcpy-server.jar automatically if absent.
    on_progress("[2/5] CHECKING SCRCPY-SERVER.JAR...");
    let mut scrcpy_path = find_scrcpy_server_jar(&paths.data_root);
    if scrcpy_path.is_none() {
        let target = tools_dir.join("scrcpy-server.jar");
        on_progress(&format!("[TO] {}", target.display()));
        on_progress("[RUN] DOWNLOADING SCRCPY-SERVER V2.7...");
        let curl = if cfg!(target_os = "windows") {
            "curl.exe"
        } else {
            "curl"
        };
        let target_str = target.to_string_lossy().into_owned();
        let res = run_command_streaming(
            curl,
            &[
                "-fSL",
                "--progress-bar",
                "-o",
                &target_str,
                SCRCPY_SERVER_DOWNLOAD_URL,
            ],
            false,
            on_progress,
        );
        match res {
            Ok(true) if target.is_file() => {
                on_progress("[PROG] 100% DOWNLOADED");
                on_progress("[OK] SCRCPY-SERVER READY");
                notes.push(format!("Downloaded scrcpy-server to {}", target.display()));
                scrcpy_path = Some(target);
            }
            Ok(_) => {
                on_progress("[ERR] SCRCPY DOWNLOAD FAILED");
                notes.push("Could not download scrcpy-server.jar (check internet)".to_string());
            }
            Err(e) => {
                on_progress(&format!("[ERR] {e}"));
                notes.push(format!("Could not download scrcpy-server.jar: {e}"));
            }
        }
    } else {
        on_progress(&format!("[OK] SCRCPY: {}", scrcpy_path.as_ref().unwrap().display()));
        notes.push("scrcpy-server.jar already available".to_string());
    }

    // 3) Locate VM engine (prefer Android SDK headless emulator for SDK images, or upstream QEMU).
    on_progress("[3/5] CHECKING VM ENGINE...");
    let sdk_emulator = find_sdk_emulator_binary(&sdk_roots);
    let mut qemu_path = find_qemu_binary_in(&paths.data_root, &sdk_roots);
    if let Some((_, ref emu_bin)) = sdk_emulator {
        on_progress(&format!("[OK] SDK EMULATOR READY: {}", emu_bin.display()));
        notes.push(format!("Android SDK headless emulator ready: {}", emu_bin.display()));
    } else if qemu_path.is_none() && cfg!(target_os = "windows") {
        on_progress(r"[TO] C:\Program Files\qemu (WINGET)");
        on_progress("[RUN] INSTALLING QEMU VIA WINGET (WAIT)...");
        match run_command_streaming(
            "winget",
            &[
                "install",
                "--id",
                "SoftwareFreedomConservancy.QEMU",
                "-e",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ],
            false,
            on_progress,
        ) {
            Ok(true) => {
                qemu_path = find_qemu_binary_in(&paths.data_root, &sdk_roots);
                if qemu_path.is_some() {
                    on_progress("[PROG] 100% QEMU INSTALLED");
                    on_progress("[OK] QEMU INSTALLED");
                    notes.push("QEMU installed via winget".to_string());
                } else {
                    on_progress("[WARN] QEMU INSTALLED - RESTART APP");
                    notes.push("Restart DroidLite to detect installed QEMU".to_string());
                }
            }
            Ok(false) => {
                on_progress("[WARN] WINGET FAILED OR CANCELLED");
                on_progress("[NEXT] INSTALL QEMU FROM QEMU.ORG");
                notes.push(
                    "Install QEMU manually from https://www.qemu.org/download/#windows".to_string(),
                );
            }
            Err(e) => {
                on_progress(&format!("[WARN] {e}"));
                on_progress("[NEXT] INSTALL QEMU FROM QEMU.ORG");
                notes.push("winget not available; install QEMU from qemu.org".to_string());
            }
        }
    } else if qemu_path.is_none() {
        on_progress("[TO] /usr/bin/qemu-system-x86_64");
        on_progress("[WARN] QEMU MISSING");
        on_progress("[NEXT] INSTALL QEMU-SYSTEM-X86 PACKAGE");
        notes.push("QEMU missing; install qemu-system-x86 package on Linux".to_string());
    } else {
        on_progress("[OK] QEMU ENGINE READY");
        notes.push(format!("QEMU ready: {}", qemu_path.as_ref().unwrap().display()));
    }

    // 4) Check or download AOSP 13 x86_64 base image.
    on_progress("[4/5] CHECKING ANDROID 13 X86_64 IMAGE...");
    let mut image_path = find_base_image_in(&paths.base_dir, &sdk_roots);
    if let Some(ref img) = image_path {
        on_progress("[OK] ANDROID IMAGE READY");
        notes.push(format!("Android image ready: {}", img.display()));
    } else if let Some(sdkm) = find_sdkmanager(&sdk_roots) {
        let sdk_target = sdk_roots
            .first()
            .cloned()
            .unwrap_or_else(|| paths.base_dir.clone())
            .join("system-images")
            .join("android-33")
            .join("default")
            .join("x86_64");
        on_progress(&format!("[TO] {}", sdk_target.display()));
        on_progress("[RUN] DOWNLOADING ANDROID 13 IMAGE...");
        let sdkm_str = sdkm.to_string_lossy().into_owned();
        let pkg = "system-images;android-33;default;x86_64";
        let res = if cfg!(target_os = "windows") {
            run_command_streaming("cmd", &["/C", &sdkm_str, pkg], true, on_progress)
        } else {
            run_command_streaming(&sdkm_str, &[pkg], true, on_progress)
        };
        match res {
            Ok(true) => {
                image_path = find_base_image_in(&paths.base_dir, &sdk_roots);
                if image_path.is_some() {
                    on_progress("[PROG] 100% IMAGE INSTALLED");
                    on_progress("[OK] ANDROID 13 IMAGE INSTALLED");
                    notes.push("Android 13 x86_64 image installed via sdkmanager".to_string());
                } else {
                    on_progress("[WARN] IMAGE NOT FOUND AFTER INSTALL");
                    notes.push("Verify Android 13 x86_64 image in SDK Manager".to_string());
                }
            }
            Ok(false) | Err(_) => {
                on_progress("[WARN] SDKMANAGER DOWNLOAD FAILED");
                on_progress("[NEXT] INSTALL ANDROID 13 IN SDK MANAGER");
                notes.push("Install Android 13 x86_64 system image via Android Studio".to_string());
            }
        }
    } else {
        on_progress(&format!("[TO] {}", paths.base_dir.join("system.img").display()));
        on_progress("[WARN] ANDROID 13 IMAGE MISSING");
        on_progress("[NEXT] INSTALL IN ANDROID STUDIO SDK MGR");
        notes.push(format!(
            "Android 13 x86_64 image missing. Place system.img in {} or install system-images;android-33;default;x86_64 via Android Studio SDK Manager.",
            paths.base_dir.display()
        ));
    }

    // 5) Ensure default config.toml and userdata.qcow2 overlay.
    on_progress("[5/5] PREPARING CONFIG & OVERLAY DISK...");
    on_progress(&format!("[TO] {}", paths.overlay_path.display()));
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
        if detect_sdk_image_info(img, &sdk_roots).is_some() && sdk_emulator.is_some() {
            on_progress("[OK] SDK AVD STORAGE MANAGED AUTOMATICALLY");
            notes.push("Using Android SDK headless emulator AVD storage".to_string());
        } else if !paths.overlay_path.exists() {
            if let Some(qemu_img) = find_qemu_img_binary(&paths.data_root, &sdk_roots) {
                if create_qcow2_overlay(
                    &CustomOverlayRunner(qemu_img),
                    img,
                    &paths.overlay_path,
                    4,
                )
                .is_ok()
                {
                    on_progress("[OK] USERDATA.QCOW2 OVERLAY CREATED");
                    notes.push("Created userdata.qcow2 (4 GB sparse)".to_string());
                } else {
                    on_progress("[WARN] OVERLAY CREATION FAILED");
                }
            } else {
                on_progress("[WARN] OVERLAY CREATION SKIPPED (NO QEMU-IMG)");
            }
        } else {
            on_progress("[OK] USERDATA.QCOW2 ALREADY EXISTS");
        }
    } else {
        on_progress("[WAIT] OVERLAY WAITING FOR ANDROID IMAGE");
    }

    Ok(SetupSummary {
        qemu_path,
        image_path,
        scrcpy_path,
        notes,
    })
}
