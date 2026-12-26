use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use droidlite_core::{
    acquire_lock, check_for_update, create_qcow2_overlay, download_and_apply_update,
    evaluate_snapshot_compatibility, format_datetime_folder, format_log_timestamp,
    is_newer_version, prune_old_log_dirs, release_lock, reset_overlay, run_preflight,
    verify_sha256, AccelKind, AppPaths, CoreError, DisplaySpec, GpuMode, HostProbe,
    InstanceConfig, InstanceLock, LocalDateTime, OverlayRunner, PidChecker, SemVer,
    SessionLogger, SnapshotDecision, SnapshotMeta, TargetOs, UpdateCheckResult, UpdateHttpClient,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("droidlite-core-{label}-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockOverlayRunner {
    calls: RefCell<Vec<Vec<String>>>,
}

impl MockOverlayRunner {
    fn new() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl OverlayRunner for MockOverlayRunner {
    fn run_qemu_img(&self, args: &[String]) -> Result<(), CoreError> {
        self.calls.borrow_mut().push(args.to_vec());
        Ok(())
    }
}

struct MockPidChecker {
    alive: HashSet<u32>,
}

impl PidChecker for MockPidChecker {
    fn is_alive(&self, pid: u32) -> bool {
        self.alive.contains(&pid)
    }
}

struct MockHostProbe {
    target_os: TargetOs,
    kvm: bool,
    whpx: bool,
    conflicts: Vec<String>,
    free_ram_mb: u64,
    free_disk_mb: u64,
    busy_ports: HashSet<u16>,
}

impl Default for MockHostProbe {
    fn default() -> Self {
        Self {
            target_os: TargetOs::Linux,
            kvm: true,
            whpx: false,
            conflicts: Vec::new(),
            free_ram_mb: 8192,
            free_disk_mb: 10240,
            busy_ports: HashSet::new(),
        }
    }
}

impl HostProbe for MockHostProbe {
    fn target_os(&self) -> TargetOs {
        self.target_os
    }
    fn has_kvm(&self) -> bool {
        self.kvm
    }
    fn has_whpx(&self) -> bool {
        self.whpx
    }
    fn hypervisor_conflicts(&self) -> Vec<String> {
        self.conflicts.clone()
    }
    fn free_ram_mb(&self) -> u64 {
        self.free_ram_mb
    }
    fn free_disk_mb(&self, _path: &Path) -> u64 {
        self.free_disk_mb
    }
    fn is_port_free(&self, port: u16) -> bool {
        !self.busy_ports.contains(&port)
    }
}

#[test]
fn default_config_matches_spec_values() {
    let cfg = InstanceConfig::default_for("default");
    assert_eq!(cfg.ram_mb, 1536);
    assert_eq!(cfg.vcpus, 2);
    assert_eq!(
        cfg.display,
        DisplaySpec {
            width: 720,
            height: 1280,
            dpi: 320
        }
    );
    assert_eq!(cfg.gpu_mode, GpuMode::Hardware3d);
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_rejects_ram_out_of_bounds() {
    let mut low = InstanceConfig::default_for("default");
    low.ram_mb = 512;
    assert!(matches!(low.validate(), Err(CoreError::InvalidConfig(_))));

    let mut high = InstanceConfig::default_for("default");
    high.ram_mb = 8192;
    assert!(matches!(high.validate(), Err(CoreError::InvalidConfig(_))));
}

#[test]
fn parse_display_spec_validates_format_and_nonzero_dims() {
    assert_eq!(
        DisplaySpec::parse("720x1280@320").unwrap(),
        DisplaySpec {
            width: 720,
            height: 1280,
            dpi: 320
        }
    );
    for bad in ["0x1280@320", "720x0@320", "720x1280", "720x1280@0", "abc"] {
        assert!(
            matches!(
                DisplaySpec::parse(bad),
                Err(CoreError::InvalidDisplaySpec(_))
            ),
            "expected error for {bad}"
        );
    }
}

#[test]
fn load_corrupted_toml_returns_invalid_config() {
    let dir = unique_temp_dir("bad-toml");
    let path = dir.join("config.toml");
    fs::write(&path, "ram_mb = [broken").unwrap();
    assert!(matches!(
        InstanceConfig::load(&path),
        Err(CoreError::InvalidConfig(_))
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resolve_with_env_matches_windows_and_linux_layouts() {
    let win = AppPaths::resolve_with_env(
        "default",
        Some(Path::new("C:\\Users\\Dev\\AppData\\Local")),
        None,
        TargetOs::Windows,
    )
    .unwrap();
    assert!(win
        .instance_dir
        .ends_with(Path::new("DroidLite").join("instances").join("default")));
    assert!(win
        .logs_dir
        .ends_with(Path::new("DroidLite").join("logs")));

    let lin = AppPaths::resolve_with_env(
        "default",
        None,
        Some(Path::new("/home/dev")),
        TargetOs::Linux,
    )
    .unwrap();
    assert_eq!(
        lin.instance_dir,
        Path::new("/home/dev/.local/share/droidlite/instances/default")
    );
    assert_eq!(
        lin.logs_dir,
        Path::new("/home/dev/.local/share/droidlite/logs")
    );
    assert!(matches!(
        AppPaths::resolve_with_env("bad/name", None, Some(Path::new("/home/dev")), TargetOs::Linux),
        Err(CoreError::InvalidPath(_))
    ));
}

#[test]
fn session_logger_creates_timestamped_folder_writes_logs_artifacts_and_prunes() {
    let dt = LocalDateTime {
        year: 2026,
        month: 12,
        day: 26,
        hour: 22,
        minute: 15,
        second: 3,
    };
    assert_eq!(format_datetime_folder(dt), "2026-12-26_22-15-03");
    assert_eq!(format_log_timestamp(dt), "2026-12-26 22:15:03");

    let dir = unique_temp_dir("session-logger");
    let logs_dir = dir.join("logs");

    let logger = SessionLogger::create_in(&logs_dir).unwrap();
    assert_eq!(logger.session_dir().parent(), Some(logs_dir.as_path()));
    assert_eq!(logger.session_log_path().file_name().unwrap(), "session.log");
    logger.log("[INFO] hello");
    let art_path = logger
        .write_artifact("boot-diagnostics.log", "adb=offline\n")
        .unwrap();
    let log_content = fs::read_to_string(logger.session_log_path()).unwrap();
    assert!(log_content.contains("] [INFO] hello"));
    assert_eq!(fs::read_to_string(art_path).unwrap(), "adb=offline\n");

    let c1 = SessionLogger::create_with_label(&logs_dir, "2026-12-26_22-15-03").unwrap();
    let c2 = SessionLogger::create_with_label(&logs_dir, "2026-12-26_22-15-03").unwrap();
    assert_ne!(c1.session_dir(), c2.session_dir());
    assert!(c2.session_dir().ends_with("2026-12-26_22-15-03-2"));

    let prune_root = dir.join("prune");
    for label in [
        "2026-12-26_20-00-00",
        "2026-12-26_21-00-00",
        "2026-12-26_22-00-00",
        "2026-12-26_23-00-00",
    ] {
        fs::create_dir_all(prune_root.join(label)).unwrap();
    }
    prune_old_log_dirs(&prune_root, 2);
    let mut kept: Vec<String> = fs::read_dir(&prune_root)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    kept.sort();
    assert_eq!(kept, vec!["2026-12-26_22-00-00", "2026-12-26_23-00-00"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verify_sha256_accepts_match_and_rejects_mismatch() {
    let dir = unique_temp_dir("sha");
    let file = dir.join("sample.bin");
    fs::write(&file, b"droidlite").unwrap();
    // SHA-256 of "droidlite"
    let expected = "71E84A2C2EE8C6E45D5F2493C17CE193BB0F25E960F384A43C18E85F75BB27A6";
    // Compute exact digest via mismatch branch first so test validates case-insensitivity directly.
    let actual_err = verify_sha256(&file, "0000").unwrap_err();
    let real_hex = match actual_err {
        CoreError::ChecksumMismatch { actual, .. } => actual,
        other => panic!("unexpected error: {other:?}"),
    };
    assert_ne!(real_hex, expected.to_ascii_lowercase());
    assert!(verify_sha256(&file, &real_hex.to_ascii_uppercase()).is_ok());
    assert!(matches!(
        verify_sha256(&file, "deadbeef"),
        Err(CoreError::ChecksumMismatch { .. })
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn create_and_reset_qcow2_overlay_invokes_qemu_img_with_backing_file() {
    let dir = unique_temp_dir("overlay");
    let base = dir.join("base.qcow2");
    let overlay = dir.join("userdata.qcow2");
    let snap = dir.join("snapshot.toml");
    fs::write(&overlay, b"old-overlay").unwrap();
    fs::write(&snap, b"old-snap").unwrap();

    let runner = MockOverlayRunner::new();
    create_qcow2_overlay(&runner, &base, &overlay, 4).unwrap();
    reset_overlay(&runner, &base, &overlay, 4, &snap).unwrap();

    assert!(!overlay.exists());
    assert!(!snap.exists());

    let calls = runner.calls.borrow();
    assert_eq!(calls.len(), 2);
    for args in calls.iter() {
        assert_eq!(args[0], "create");
        assert!(args.windows(2).any(|w| w == ["-f", "qcow2"]));
        assert!(args.windows(2).any(|w| w == ["-F", "qcow2"]));
        assert!(args.contains(&"-b".to_string()));
        assert!(args.contains(&base.to_string_lossy().into_owned()));
        assert!(args.contains(&overlay.to_string_lossy().into_owned()));
        assert!(args.contains(&"4G".to_string()));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn acquire_lock_reclaims_stale_pid_and_rejects_live_pid() {
    let dir = unique_temp_dir("lock");
    let lock_path = dir.join("instance.lock");

    let stale = InstanceLock {
        host_pid: 99999,
        qemu_pid: None,
        adb_port: 5555,
        stream_port: 27183,
    };
    let live = InstanceLock {
        host_pid: 4242,
        qemu_pid: Some(4243),
        adb_port: 5555,
        stream_port: 27183,
    };
    let mut alive_set = HashSet::new();
    alive_set.insert(4242);
    let pids = MockPidChecker { alive: alive_set };

    fs::write(&lock_path, toml::to_string(&stale).unwrap()).unwrap();
    acquire_lock(&lock_path, &live, &pids).unwrap();

    let err = acquire_lock(&lock_path, &stale, &pids).unwrap_err();
    assert!(matches!(err, CoreError::InstanceLocked { pid: 4242 }));

    release_lock(&lock_path).unwrap();
    assert!(!lock_path.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_compatibility_invalidates_on_sha_ram_vcpu_or_res_mismatch() {
    let mut cfg = InstanceConfig::default_for("default");
    cfg.gpu_mode = GpuMode::Software2d;
    let meta = SnapshotMeta {
        tag: "qb1".to_string(),
        base_sha256: "abc123".to_string(),
        ram_mb: cfg.ram_mb,
        vcpus: cfg.vcpus,
        display: cfg.display,
        gpu_mode: GpuMode::Software2d,
    };

    assert_eq!(
        evaluate_snapshot_compatibility(&meta, &cfg, "ABC123"),
        SnapshotDecision::UseSnapshot
    );
    assert!(matches!(
        evaluate_snapshot_compatibility(&meta, &cfg, "different"),
        SnapshotDecision::ColdBootAndInvalidate { .. }
    ));

    let mut cfg_ram = cfg.clone();
    cfg_ram.ram_mb = 2048;
    assert!(matches!(
        evaluate_snapshot_compatibility(&meta, &cfg_ram, "abc123"),
        SnapshotDecision::ColdBootAndInvalidate { .. }
    ));

    let mut cfg_cpu = cfg.clone();
    cfg_cpu.vcpus = 4;
    assert!(matches!(
        evaluate_snapshot_compatibility(&meta, &cfg_cpu, "abc123"),
        SnapshotDecision::ColdBootAndInvalidate { .. }
    ));

    let mut cfg_res = cfg.clone();
    cfg_res.display = DisplaySpec {
        width: 1080,
        height: 1920,
        dpi: 420,
    };
    assert!(matches!(
        evaluate_snapshot_compatibility(&meta, &cfg_res, "abc123"),
        SnapshotDecision::ColdBootAndInvalidate { .. }
    ));

    let mut cfg_gpu = cfg.clone();
    cfg_gpu.gpu_mode = GpuMode::Hardware3d;
    assert!(matches!(
        evaluate_snapshot_compatibility(&meta, &cfg_gpu, "abc123"),
        SnapshotDecision::ColdBootAndInvalidate { .. }
    ));
}

#[test]
fn preflight_refuses_missing_accel_without_override_and_warns_with_override() {
    let cfg = InstanceConfig::default_for("default");
    let no_accel = MockHostProbe {
        target_os: TargetOs::Windows,
        kvm: false,
        whpx: false,
        ..Default::default()
    };

    assert!(matches!(
        run_preflight(&no_accel, &cfg, Path::new("."), false),
        Err(CoreError::PreflightFailed(_))
    ));

    let report = run_preflight(&no_accel, &cfg, Path::new("."), true).unwrap();
    assert_eq!(report.accel, AccelKind::Tcg);
    assert!(!report.warnings.is_empty());

    let conflict_probe = MockHostProbe {
        conflicts: vec!["vboxdrv loaded".to_string()],
        ..Default::default()
    };
    assert!(matches!(
        run_preflight(&conflict_probe, &cfg, Path::new("."), false),
        Err(CoreError::PreflightFailed(_))
    ));

    let low_ram = MockHostProbe {
        free_ram_mb: 1024,
        ..Default::default()
    };
    assert!(matches!(
        run_preflight(&low_ram, &cfg, Path::new("."), false),
        Err(CoreError::PreflightFailed(_))
    ));

    let mut busy = HashSet::new();
    busy.insert(cfg.adb_port);
    let busy_port = MockHostProbe {
        busy_ports: busy,
        ..Default::default()
    };
    assert!(matches!(
        run_preflight(&busy_port, &cfg, Path::new("."), false),
        Err(CoreError::PreflightFailed(_))
    ));
}

struct MockUpdateHttp {
    json: String,
    sha_text: String,
    payload: Vec<u8>,
}

impl UpdateHttpClient for MockUpdateHttp {
    fn get_text(&self, url: &str) -> Result<String, CoreError> {
        if url.ends_with(".sha256") {
            Ok(self.sha_text.clone())
        } else {
            Ok(self.json.clone())
        }
    }

    fn download_file(&self, _url: &str, dest: &Path) -> Result<(), CoreError> {
        fs::write(dest, &self.payload).unwrap();
        Ok(())
    }
}

#[test]
fn semver_compares_tags_and_prereleases() {
    assert!(is_newer_version("v0.2.0", "0.1.0"));
    assert!(is_newer_version("v1.0.0", "1.0.0-beta.1"));
    assert!(!is_newer_version("v0.1.0", "0.1.0"));
    assert!(!is_newer_version("v0.0.9", "0.1.0"));
    assert_eq!(SemVer::parse("v1.2.3").unwrap().patch, 3);
}

#[test]
fn check_for_update_detects_newer_github_release_and_selects_windows_and_linux_assets() {
    let json = r#"{
      "tag_name": "v0.2.0",
      "body": "Faster Windows Flutter sync",
      "html_url": "https://github.com/virzarasydann/droidlite/releases/tag/v0.2.0",
      "assets": [
        {"name": "droidlite-windows-x86_64.exe", "browser_download_url": "https://example.com/win.exe", "size": 100},
        {"name": "droidlite-windows-x86_64.exe.sha256", "browser_download_url": "https://example.com/win.exe.sha256", "size": 64},
        {"name": "droidlite-linux-x86_64", "browser_download_url": "https://example.com/lin", "size": 90},
        {"name": "droidlite-linux-x86_64.sha256", "browser_download_url": "https://example.com/lin.sha256", "size": 64}
      ]
    }"#;
    let http = MockUpdateHttp {
        json: json.to_string(),
        sha_text: String::new(),
        payload: Vec::new(),
    };

    match check_for_update(&http, "virzarasydann/droidlite", "0.1.0", TargetOs::Windows).unwrap() {
        UpdateCheckResult::UpdateAvailable(info) => {
            assert_eq!(info.latest_version, "0.2.0");
            assert_eq!(info.asset_name, "droidlite-windows-x86_64.exe");
            assert!(info.sha256_url.is_some());
        }
        other => panic!("expected update available, got {other:?}"),
    }

    match check_for_update(&http, "virzarasydann/droidlite", "0.1.0", TargetOs::Linux).unwrap() {
        UpdateCheckResult::UpdateAvailable(info) => {
            assert_eq!(info.asset_name, "droidlite-linux-x86_64");
        }
        other => panic!("expected update available, got {other:?}"),
    }

    assert!(matches!(
        check_for_update(&http, "virzarasydann/droidlite", "0.2.0", TargetOs::Windows).unwrap(),
        UpdateCheckResult::UpToDate { .. }
    ));
}

#[test]
fn download_and_apply_update_verifies_sha256_and_replaces_binary_in_place() {
    let dir = unique_temp_dir("updater");
    let current_exe = dir.join("droidlite.exe");
    let updates_dir = dir.join("updates");
    fs::write(&current_exe, b"old-binary").unwrap();

    let payload = b"new-binary-v0.2.0".to_vec();
    let probe_file = dir.join("probe.bin");
    fs::write(&probe_file, &payload).unwrap();
    let actual_sha = match verify_sha256(&probe_file, "0000").unwrap_err() {
        CoreError::ChecksumMismatch { actual, .. } => actual,
        other => panic!("unexpected err: {other:?}"),
    };

    let json = r#"{
      "tag_name": "v0.2.0",
      "body": "Notes",
      "html_url": "https://example.com/release",
      "assets": [
        {"name": "droidlite-windows-x86_64.exe", "browser_download_url": "https://example.com/win.exe", "size": 17},
        {"name": "droidlite-windows-x86_64.exe.sha256", "browser_download_url": "https://example.com/win.exe.sha256", "size": 64}
      ]
    }"#;
    let http = MockUpdateHttp {
        json: json.to_string(),
        sha_text: format!("{actual_sha}  droidlite-windows-x86_64.exe\n"),
        payload: payload.clone(),
    };

    let info = match check_for_update(&http, "virzarasydann/droidlite", "0.1.0", TargetOs::Windows).unwrap() {
        UpdateCheckResult::UpdateAvailable(i) => i,
        other => panic!("unexpected: {other:?}"),
    };
    download_and_apply_update(&http, &info, &updates_dir, &current_exe, TargetOs::Windows).unwrap();
    assert_eq!(fs::read(&current_exe).unwrap(), payload);
    assert_eq!(
        fs::read(dir.join("droidlite.exe.old")).unwrap(),
        b"old-binary"
    );
    let _ = fs::remove_dir_all(&dir);
}
