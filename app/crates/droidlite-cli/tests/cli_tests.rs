use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use droidlite_adb::{AdbClient, AdbError, CommandOutput, CommandRunner};
use droidlite_cli::{
    build_flutter_run_stream_config, build_linux_kvm_enable_script, build_sdk_emulator_args,
    compute_sdk_emulator_resources, detect_sdk_image_info, diagnose_linux_kvm, find_base_image_in,
    find_qemu_binary_in, format_sdk_boot_failure_hint, invalidate_sdk_snapshot,
    is_android_sdk_internal_qemu, parse_percent_from_line, prepare_sdk_avd, sanitize_stream_line,
    sdk_avd_dir, sdk_boot_timeout_secs, sdk_snapshot_is_valid, should_recover_scrcpy_server,
    write_sdk_snapshot_fingerprint,
    AccelDiagnosis, DroidLiteApp, SdkAvdSpec, SdkGpuMode, SdkResourcePlan, SdkSnapshotMode,
    SDK_READY_SNAPSHOT_NAME,
};
use droidlite_core::{
    AppPaths, CoreError, GpuMode, HostProbe, InstanceConfig, OverlayRunner, PidChecker, TargetOs,
};
use droidlite_vmm::{VmBackend, VmError, VmStartSpec, VmStatus};

fn unique_paths(label: &str) -> (PathBuf, AppPaths) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("droidlite-cli-{label}-{nanos}"));
    fs::create_dir_all(&root).unwrap();
    let paths =
        AppPaths::resolve_with_env("default", None, Some(&root), TargetOs::Linux).unwrap();
    fs::create_dir_all(&paths.base_dir).unwrap();
    fs::create_dir_all(&paths.instance_dir).unwrap();
    (root, paths)
}

struct MockBackend {
    events: Rc<RefCell<Vec<String>>>,
    start_calls: usize,
}

impl VmBackend for MockBackend {
    fn start(&mut self, _spec: &VmStartSpec) -> Result<u32, VmError> {
        self.start_calls += 1;
        self.events.borrow_mut().push("vm_start".to_string());
        Ok(1234)
    }

    fn stop(&mut self) -> Result<(), VmError> {
        self.events.borrow_mut().push("vm_stop".to_string());
        Ok(())
    }

    fn kill(&mut self) -> Result<(), VmError> {
        self.events.borrow_mut().push("vm_kill".to_string());
        Ok(())
    }

    fn save_snapshot(&mut self, tag: &str) -> Result<(), VmError> {
        self.events.borrow_mut().push(format!("savevm:{tag}"));
        Ok(())
    }

    fn load_snapshot(&mut self, tag: &str) -> Result<(), VmError> {
        self.events.borrow_mut().push(format!("loadvm:{tag}"));
        Ok(())
    }

    fn health_status(&mut self) -> VmStatus {
        VmStatus::Stopped
    }
}

struct MockRunner {
    events: Rc<RefCell<Vec<String>>>,
    responses: RefCell<VecDeque<CommandOutput>>,
}

impl CommandRunner for MockRunner {
    fn run(&self, program: &Path, args: &[OsString]) -> Result<CommandOutput, AdbError> {
        let joined = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        self.events
            .borrow_mut()
            .push(format!("{}:{joined}", program.display()));
        Ok(self.responses.borrow_mut().pop_front().unwrap_or(CommandOutput {
            status_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }
}

struct MockProbe {
    kvm: bool,
}

impl HostProbe for MockProbe {
    fn target_os(&self) -> TargetOs {
        TargetOs::Linux
    }
    fn has_kvm(&self) -> bool {
        self.kvm
    }
    fn has_whpx(&self) -> bool {
        false
    }
    fn hypervisor_conflicts(&self) -> Vec<String> {
        Vec::new()
    }
    fn free_ram_mb(&self) -> u64 {
        8192
    }
    fn free_disk_mb(&self, _path: &Path) -> u64 {
        10240
    }
    fn is_port_free(&self, _port: u16) -> bool {
        true
    }
}

struct MockOverlay {
    events: Rc<RefCell<Vec<String>>>,
}

impl OverlayRunner for MockOverlay {
    fn run_qemu_img(&self, args: &[String]) -> Result<(), CoreError> {
        self.events
            .borrow_mut()
            .push(format!("qemu-img:{}", args.join(" ")));
        Ok(())
    }
}

struct MockPids(HashSet<u32>);

impl PidChecker for MockPids {
    fn is_alive(&self, pid: u32) -> bool {
        self.0.contains(&pid)
    }
}

fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        status_code: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
    }
}

#[test]
fn start_runs_preflight_vm_adb_boot_tuning_and_clean_stop() {
    let (root, paths) = unique_paths("start-stop");
    let cfg = InstanceConfig::default_for("default");
    cfg.save(&paths.config_path).unwrap();

    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events: Rc::clone(&events),
        responses: RefCell::new(VecDeque::from([
            ok("connected to 127.0.0.1:5555"),
            ok("List of devices attached\n127.0.0.1:5555\tdevice\n"),
            ok("1\n"),
            ok(""),
            ok(""),
            ok(""),
            ok(""),
            ok(""),
        ])),
    };
    let mut app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    )
    .with_pid_checker(MockPids(HashSet::new()))
    .with_boot_timing(Duration::from_millis(200), Duration::from_millis(5));

    app.start(&paths, &cfg, false, false, false).unwrap();
    assert!(paths.lock_path.exists());
    app.stop(&paths, None).unwrap();
    assert!(!paths.lock_path.exists());

    let log = events.borrow();
    let vm_start_idx = log.iter().position(|e| e == "vm_start").unwrap();
    let connect_idx = log.iter().position(|e| e.contains("connect 127.0.0.1:5555")).unwrap();
    let boot_idx = log.iter().position(|e| e.contains("getprop sys.boot_completed")).unwrap();
    let anim_idx = log.iter().position(|e| e.contains("window_animation_scale 0")).unwrap();
    let disconnect_idx = log.iter().position(|e| e.contains("disconnect 127.0.0.1:5555")).unwrap();
    let vm_stop_idx = log.iter().position(|e| e == "vm_stop").unwrap();

    assert!(vm_start_idx < connect_idx);
    assert!(connect_idx < boot_idx);
    assert!(boot_idx < anim_idx);
    assert!(anim_idx < disconnect_idx);
    assert!(disconnect_idx < vm_stop_idx);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn start_rejects_quick_boot_when_gpu_mode_is_hardware_3d() {
    let (root, paths) = unique_paths("qb-reject");
    let mut cfg = InstanceConfig::default_for("default");
    cfg.gpu_mode = GpuMode::Hardware3d;

    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events: Rc::clone(&events),
        responses: RefCell::new(VecDeque::new()),
    };
    let mut app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    );

    let err = app.start(&paths, &cfg, true, false, false).unwrap_err();
    assert!(err.contains("hardware3d") || err.contains("Quick Boot"));
    assert!(events.borrow().is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn reset_requires_confirmation_and_wipes_overlay_when_confirmed() {
    let (root, paths) = unique_paths("reset");
    let cfg = InstanceConfig::default_for("default");
    cfg.save(&paths.config_path).unwrap();
    fs::write(&paths.overlay_path, b"old-userdata").unwrap();
    fs::write(&paths.snapshot_meta_path, b"old-snap").unwrap();

    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events: Rc::clone(&events),
        responses: RefCell::new(VecDeque::new()),
    };
    let mut app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    )
    .with_overlay_runner(MockOverlay {
        events: Rc::clone(&events),
    });

    assert!(app.reset(&paths, &cfg, false).is_err());
    assert!(paths.overlay_path.exists());

    app.reset(&paths, &cfg, true).unwrap();
    assert!(!paths.overlay_path.exists());
    assert!(!paths.snapshot_meta_path.exists());
    let log = events.borrow();
    assert!(log.iter().any(|e| e == "vm_stop"));
    assert!(log.iter().any(|e| e.starts_with("qemu-img:create")));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn doctor_reports_hypervisor_adb_flutter_and_image_status() {
    let (root, paths) = unique_paths("doctor");
    let cfg = InstanceConfig::default_for("default");

    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events,
        responses: RefCell::new(VecDeque::from([ok(
            r#"[{"id":"127.0.0.1:5555","name":"DroidLite","targetPlatform":"android-x64"}]"#,
        )])),
    };
    let app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    )
    .with_flutter_bin(Some(PathBuf::from("flutter")));

    let checks = app.doctor(&paths, &cfg);
    let names: Vec<&str> = checks.iter().map(|c| c.name.as_str()).collect();
    for expected in [
        "hypervisor",
        "ram",
        "disk",
        "adb",
        "flutter_devices",
        "base_image",
        "stale_lock",
    ] {
        assert!(names.contains(&expected), "missing doctor check: {expected}");
    }
    let flutter = checks.iter().find(|c| c.name == "flutter_devices").unwrap();
    assert!(flutter.ok);
    let base = checks.iter().find(|c| c.name == "base_image").unwrap();
    assert!(!base.ok);
    for extra in ["qemu", "ffmpeg_decoder", "scrcpy_server"] {
        assert!(names.contains(&extra), "missing extra doctor check: {extra}");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn prepare_flutter_session_applies_tuning_reverses_and_waits_for_flutter() {
    let (root, paths) = unique_paths("flutter-prep");
    let cfg = InstanceConfig::default_for("default");
    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events: Rc::clone(&events),
        responses: RefCell::new(VecDeque::from([
            ok(""), // window_animation_scale
            ok(""), // transition_animation_scale
            ok(""), // animator_duration_scale
            ok(""), // screen_off_timeout
            ok(""), // stay_on_while_plugged_in
            ok(""), // debug.hwui.renderer skiagl
            ok(""), // verifier_verify_adb_installs 0
            ok(""), // package_verifier_enable 0
            ok(""), // anr_show_background 0
            ok(""), // wm dismiss-keyguard
            ok(""), // reverse 3000
            ok(r#"[{"id":"127.0.0.1:5555","name":"DroidLite","targetPlatform":"android-x64"}]"#),
        ])),
    };
    let app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    )
    .with_flutter_bin(Some(PathBuf::from("flutter")))
    .with_boot_timing(Duration::from_millis(200), Duration::from_millis(5));

    app.prepare_flutter_session(&cfg, &[3000]).unwrap();
    let log = events.borrow();
    assert!(log.iter().any(|e| e.contains("debug.hwui.renderer skiagl")));
    assert!(log.iter().any(|e| e.contains("reverse tcp:3000 tcp:3000")));
    assert!(log.iter().any(|e| e.contains("devices --machine")));
    let _ = paths;
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cleanup_stale_adb_disconnects_offline_device() {
    let (root, _paths) = unique_paths("cleanup-adb");
    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = MockBackend {
        events: Rc::clone(&events),
        start_calls: 0,
    };
    let runner = MockRunner {
        events: Rc::clone(&events),
        responses: RefCell::new(VecDeque::from([
            ok("List of devices attached\n127.0.0.1:5555\toffline\n"),
            ok(""),
        ])),
    };
    let app = DroidLiteApp::new(
        backend,
        AdbClient::new(PathBuf::from("adb"), runner),
        MockProbe { kvm: true },
    );

    assert_eq!(app.cleanup_stale_adb(5555).unwrap(), 1);
    assert!(events.borrow().iter().any(|e| e.contains("disconnect 127.0.0.1:5555")));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn find_base_image_in_discovers_local_and_android_sdk_x86_64_images() {
    let (root, paths) = unique_paths("find-img");
    let sdk = root.join("AndroidSdk");
    let sdk_img = sdk
        .join("system-images")
        .join("android-33")
        .join("default")
        .join("x86_64")
        .join("system.img");
    fs::create_dir_all(sdk_img.parent().unwrap()).unwrap();
    fs::write(&sdk_img, b"img").unwrap();

    assert_eq!(
        find_base_image_in(&paths.base_dir, &[sdk.clone()]),
        Some(sdk_img)
    );

    let local_img = paths.base_dir.join("system.img");
    fs::write(&local_img, b"local").unwrap();
    assert_eq!(find_base_image_in(&paths.base_dir, &[sdk]), Some(local_img));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sanitize_stream_line_strips_ansi_and_carriage_return_spinners() {
    assert_eq!(
        sanitize_stream_line("old\r\x1b[32mDownloading 45%\x1b[0m\r"),
        Some("Downloading 45%".to_string())
    );
    assert_eq!(sanitize_stream_line("  |  "), None);
    assert_eq!(sanitize_stream_line("\r/\r-\r\\"), None);
}

#[test]
fn parse_percent_from_line_handles_curl_winget_and_sdkmanager_formats() {
    assert_eq!(parse_percent_from_line("###### 47.2%"), Some(47));
    assert_eq!(parse_percent_from_line("Fetch: 100%"), Some(100));
    assert_eq!(parse_percent_from_line("12.5 MB / 50.0 MB"), Some(25));
    assert_eq!(parse_percent_from_line("512 KB / 1024 KB"), Some(50));
    assert_eq!(parse_percent_from_line("no progress here"), None);
}

#[test]
fn diagnose_linux_kvm_detects_intel_amd_ready_and_unsupported() {
    assert_eq!(diagnose_linux_kvm("", true, true), AccelDiagnosis::Ready);
    assert_eq!(
        diagnose_linux_kvm("flags : fpu vmx sse4_2", false, false),
        AccelDiagnosis::NeedsLinuxKvmEnable {
            module: "kvm_intel",
            dev_kvm_exists: false,
        }
    );
    assert_eq!(
        diagnose_linux_kvm("flags : fpu svm sse4_2", true, false),
        AccelDiagnosis::NeedsLinuxKvmEnable {
            module: "kvm_amd",
            dev_kvm_exists: true,
        }
    );
    assert!(matches!(
        diagnose_linux_kvm("flags : fpu sse4_2", false, false),
        AccelDiagnosis::HardwareUnsupported(_)
    ));
}

#[test]
fn build_linux_kvm_enable_script_validates_inputs_and_builds_safe_script() {
    let ok = build_linux_kvm_enable_script("kvm_intel", "virza").unwrap();
    assert!(ok.contains("modprobe kvm && modprobe kvm_intel"));
    assert!(ok.contains("usermod -aG kvm virza"));
    assert!(build_linux_kvm_enable_script("bad_mod", "virza").is_err());
    assert!(build_linux_kvm_enable_script("kvm_intel", "bad;user").is_err());
}

#[test]
fn find_qemu_binary_in_ignores_android_sdk_internal_qt_qemu() {
    let (root, paths) = unique_paths("ignore-sdk-qemu");
    let sdk = root.join("AndroidSdk");
    let bin = if cfg!(target_os = "windows") {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };
    let plat = if cfg!(target_os = "windows") {
        "windows-x86_64"
    } else {
        "linux-x86_64"
    };
    let internal = sdk.join("emulator").join("qemu").join(plat).join(bin);
    fs::create_dir_all(internal.parent().unwrap()).unwrap();
    fs::write(&internal, b"").unwrap();

    assert!(is_android_sdk_internal_qemu(&internal));
    if let Some(found) = find_qemu_binary_in(&paths.data_root, &[sdk]) {
        assert!(!is_android_sdk_internal_qemu(&found));
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn prepare_sdk_avd_and_args_generate_headless_flutter_avd() {
    let (root, _paths) = unique_paths("sdk-avd");
    let sdk = root.join("AndroidSdk");
    let img = sdk
        .join("system-images")
        .join("android-33")
        .join("default")
        .join("x86_64")
        .join("system.img");
    fs::create_dir_all(img.parent().unwrap()).unwrap();
    fs::write(&img, b"img").unwrap();

    let info = detect_sdk_image_info(&img, &[sdk.clone()]).unwrap();
    assert_eq!(info.api_target, "android-33");
    assert_eq!(info.sysdir_rel, "system-images/android-33/default/x86_64/");

    let spec = SdkAvdSpec {
        avd_name: "droidlite_default".to_string(),
        sdk_root: sdk,
        avd_home: root.join("avd"),
        api_target: info.api_target,
        sysdir_rel: info.sysdir_rel,
        tag_id: info.tag_id,
        ram_mb: 1536,
        vcpus: 2,
        vm_heap_mb: 384,
        gpu_mode: SdkGpuMode::Auto,
        width: 720,
        height: 1280,
        dpi: 320,
        console_port: 5554,
        snapshot_mode: SdkSnapshotMode::ColdBootNoSnapshot,
    };
    let avd_dir = prepare_sdk_avd(&spec).unwrap();
    let cfg = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
    assert!(cfg.contains("PlayStore.enabled=false"));
    assert!(cfg.contains("image.sysdir.1=system-images/android-33/default/x86_64/"));
    assert!(cfg.contains("vm.heapSize=384"));
    assert!(cfg.contains("hw.gpu.mode=auto"));
    assert!(cfg.contains("fastboot.forceColdBoot=yes"));
    assert!(cfg.contains("hw.gps=no"));
    assert!(cfg.contains("hw.sensors.proximity=no"));
    assert!(cfg.contains("hw.sensors.orientation=no"));
    assert!(cfg.contains("hw.sensors.magnetic_field=no"));
    assert!(cfg.contains("hw.sensors.temperature=no"));
    let qb = fs::read_to_string(avd_dir.join("quickbootChoice.ini")).unwrap();
    assert!(qb.contains("saveOnExit = false"));

    let args = build_sdk_emulator_args(&spec);
    assert!(args.contains(&"-no-window".to_string()));
    assert!(args.contains(&"-no-boot-anim".to_string()));
    assert!(args.contains(&"-no-snapshot-load".to_string()));
    assert!(args.contains(&"-no-snapshot-save".to_string()));
    assert!(!args.contains(&"-no-metrics".to_string()));
    assert!(args.contains(&"-port".to_string()));
    assert!(args.windows(2).any(|w| w == ["-gpu", "auto"]));
    assert!(!args.contains(&"-Vulkan".to_string()));
    assert!(args.windows(2).any(|w| w == ["-camera-back", "none"]));
    assert!(args.windows(2).any(|w| w == ["-camera-front", "none"]));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sdk_snapshot_modes_prepare_avd_and_args_properly() {
    let (root, _paths) = unique_paths("sdk-snap-modes");
    let mut spec = SdkAvdSpec {
        avd_name: "droidlite_default".to_string(),
        sdk_root: root.join("sdk"),
        avd_home: root.join("avd"),
        api_target: "android-33".to_string(),
        sysdir_rel: "system-images/android-33/default/x86_64/".to_string(),
        tag_id: "default".to_string(),
        ram_mb: 1536,
        vcpus: 2,
        vm_heap_mb: 256,
        gpu_mode: SdkGpuMode::Auto,
        width: 720,
        height: 1280,
        dpi: 320,
        console_port: 5554,
        snapshot_mode: SdkSnapshotMode::ColdBootSaveReady,
    };

    let avd_dir = prepare_sdk_avd(&spec).unwrap();
    let cfg = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
    assert!(cfg.contains("fastboot.forceColdBoot=no"));
    let qb = fs::read_to_string(avd_dir.join("quickbootChoice.ini")).unwrap();
    assert_eq!(qb, "saveOnExit = false\n");
    let cold_save_args = build_sdk_emulator_args(&spec);
    assert!(cold_save_args.contains(&"-no-snapshot-load".to_string()));
    assert!(!cold_save_args.contains(&"-no-snapshot-save".to_string()));
    assert!(!cold_save_args.contains(&"-snapshot".to_string()));

    spec.snapshot_mode = SdkSnapshotMode::LoadNamed(SDK_READY_SNAPSHOT_NAME.to_string());
    let avd_dir_load = prepare_sdk_avd(&spec).unwrap();
    assert_eq!(avd_dir_load, sdk_avd_dir(&spec));
    let load_cfg = fs::read_to_string(avd_dir_load.join("config.ini")).unwrap();
    assert!(load_cfg.contains("fastboot.forceColdBoot=no"));
    let load_args = build_sdk_emulator_args(&spec);
    assert!(load_args
        .windows(2)
        .any(|w| w == ["-snapshot", SDK_READY_SNAPSHOT_NAME]));
    assert!(load_args.contains(&"-no-snapshot-save".to_string()));
    assert!(!load_args.contains(&"-no-snapshot-load".to_string()));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sdk_snapshot_fingerprint_validation_and_invalidation() {
    let (root, _paths) = unique_paths("sdk-snap-fp");
    let avd_dir = root.join("droidlite_default.avd");
    let snap_dir = avd_dir.join("snapshots").join(SDK_READY_SNAPSHOT_NAME);
    fs::create_dir_all(&snap_dir).unwrap();

    // Missing snapshot.pb must return false and refuse writing fingerprint.
    assert!(!sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1"));
    assert!(write_sdk_snapshot_fingerprint(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1").is_err());

    fs::write(snap_dir.join("snapshot.pb"), b"proto").unwrap();
    assert!(!sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1"));

    write_sdk_snapshot_fingerprint(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1").unwrap();
    assert!(sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1"));
    assert!(!sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp2"));

    invalidate_sdk_snapshot(&avd_dir, SDK_READY_SNAPSHOT_NAME);
    assert!(!snap_dir.exists());
    assert!(!sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, "fp1"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sdk_boot_timeout_secs_uses_defaults_and_clamps_env_override() {
    assert_eq!(sdk_boot_timeout_secs(false, None), 360);
    assert_eq!(sdk_boot_timeout_secs(true, None), 60);
    assert_eq!(sdk_boot_timeout_secs(false, Some("420")), 420);
    assert_eq!(sdk_boot_timeout_secs(true, Some("90")), 90);
    assert_eq!(sdk_boot_timeout_secs(false, Some("10")), 360);
    assert_eq!(sdk_boot_timeout_secs(false, Some("5000")), 1800);
    assert_eq!(sdk_boot_timeout_secs(true, Some("invalid")), 60);
}

#[test]
fn compute_sdk_emulator_resources_scales_ram_heap_and_vcpus_without_crushing_aosp13() {
    // Plenty of host RAM & cores: upgrades default 1536 MB / 2 vCPU to smooth AOSP 13 2048 MB / 4 vCPU.
    let plenty: SdkResourcePlan = compute_sdk_emulator_resources(1536, 2, 6144, 8);
    assert_eq!(plenty.ram_mb, 2048);
    assert_eq!(plenty.vm_heap_mb, 384);
    assert_eq!(plenty.vcpus, 4);
    assert!(!plenty.low_ram_warning);

    // 6-core host: steps up to 3 vCPUs while leaving cores for host rendering.
    let six_core = compute_sdk_emulator_resources(1536, 2, 4096, 6);
    assert_eq!(six_core.vcpus, 3);

    // Moderate free RAM (2400 MB) on 4-core host: keeps 1536 MB & 2 vCPUs (do not starve host).
    let moderate = compute_sdk_emulator_resources(1536, 2, 2400, 4);
    assert_eq!(moderate.ram_mb, 1536);
    assert_eq!(moderate.vm_heap_mb, 256);
    assert_eq!(moderate.vcpus, 2);
    assert!(!moderate.low_ram_warning);

    // Tight host RAM (1800 MB): steps down to 1280 MB rather than 1024 MB.
    let tight = compute_sdk_emulator_resources(1536, 2, 1800, 4);
    assert_eq!(tight.ram_mb, 1280);
    assert_eq!(tight.vm_heap_mb, 256);
    assert!(!tight.low_ram_warning);

    // Very low host RAM (1200 MB): clamps safely to 1024 MB and sets low_ram_warning.
    let very_low = compute_sdk_emulator_resources(1536, 2, 1200, 2);
    assert_eq!(very_low.ram_mb, 1024);
    assert_eq!(very_low.vm_heap_mb, 192);
    assert_eq!(very_low.vcpus, 2);
    assert!(very_low.low_ram_warning);

    // Explicit user config (> 1536 MB) respected within host headroom.
    let custom = compute_sdk_emulator_resources(3072, 4, 8192, 8);
    assert_eq!(custom.ram_mb, 3072);
    assert_eq!(custom.vm_heap_mb, 384);
    assert_eq!(custom.vcpus, 4);
}

#[test]
fn sdk_gpu_mode_respects_env_override_and_falls_back_safely() {
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(None, GpuMode::Hardware3d),
        SdkGpuMode::Auto
    );
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(Some("host"), GpuMode::Hardware3d),
        SdkGpuMode::Host
    );
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(None, GpuMode::Software2d),
        SdkGpuMode::SwiftShaderIndirect
    );
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(Some("angle_indirect"), GpuMode::Hardware3d),
        SdkGpuMode::AngleIndirect
    );
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(Some("swiftshader"), GpuMode::Hardware3d),
        SdkGpuMode::SwiftShaderIndirect
    );
    assert_eq!(
        SdkGpuMode::from_env_or_gpu_mode(Some("invalid_value"), GpuMode::Hardware3d),
        SdkGpuMode::Auto
    );
}

#[test]
fn flutter_run_stream_config_and_gpu_failure_hints_match_smooth_defaults() {
    let cfg = build_flutter_run_stream_config(
        "emulator-5554",
        27183,
        PathBuf::from("scrcpy-server.jar"),
    );
    assert_eq!(cfg.max_size, 720);
    assert_eq!(cfg.bit_rate, 1_500_000);
    assert_eq!(cfg.max_fps, 24);

    assert!(format_sdk_boot_failure_hint(true).contains("DROIDLITE_SDK_GPU=swiftshader_indirect"));
    assert!(format_sdk_boot_failure_hint(false).contains("DROIDLITE_SDK_GPU=swiftshader_indirect"));
}

#[test]
fn should_recover_scrcpy_server_triggers_on_dead_server_or_repeated_reconnects() {
    assert!(!should_recover_scrcpy_server(true, true, None));
    assert!(!should_recover_scrcpy_server(true, false, Some(10)));
    assert!(should_recover_scrcpy_server(false, false, None));
    assert!(!should_recover_scrcpy_server(false, true, Some(2)));
    assert!(should_recover_scrcpy_server(false, true, Some(4)));
}
