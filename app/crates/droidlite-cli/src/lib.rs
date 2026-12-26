pub mod orchestrator;
pub mod sdk_emulator;
pub mod setup;

pub use orchestrator::{DoctorCheck, DroidLiteApp};
pub use sdk_emulator::{
    build_sdk_emulator_args, compute_sdk_emulator_resources, invalidate_sdk_snapshot,
    prepare_sdk_avd, sdk_avd_dir, sdk_boot_timeout_secs, sdk_snapshot_is_valid,
    write_sdk_snapshot_fingerprint, SdkAvdSpec, SdkEmulatorProcess, SdkGpuMode, SdkResourcePlan,
    SdkSnapshotMode, SDK_READY_SNAPSHOT_NAME,
};
pub use setup::{
    build_linux_kvm_enable_script, detect_sdk_image_info, diagnose_linux_kvm, discover_sdk_roots,
    find_base_image, find_base_image_in, find_qemu_binary_in, find_qemu_img_binary,
    find_sdk_emulator_binary, is_android_sdk_internal_qemu, parse_percent_from_line,
    run_auto_setup, sanitize_stream_line, try_enable_hardware_accel, AccelDiagnosis, SdkImageInfo,
    SetupSummary,
};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand};
use droidlite_adb::{
    build_flutter_emulator_run_args, find_adb_binary, find_flutter_binary, AdbClient,
    AdbDeviceState, OsCommandRunner,
};
use droidlite_core::{
    check_for_update, cleanup_old_binary_backup, download_and_apply_update, AppPaths, DisplaySpec,
    HostProbe, ImageManifest, InstanceConfig, OsCurlHttpClient, SessionLogger, SystemHostProbe,
    TargetOs, UpdateCheckResult, UpdateConfig, UpdateInfo,
};
use droidlite_display::{
    build_default_decoder_chain, find_ffmpeg_binary, find_scrcpy_server_jar,
    parse_raw_screencap, run_viewer_with_options, start_scrcpy_session, ControlMessage,
    DecoderChain, DisplayConfig, ScrcpyServerProcess, ScrcpyStreamHandle, SetupPhase,
    SoftwareFallbackDecoder, TouchAction, UpdateNotification, ViewerEvent, ViewerOptions,
    ViewerStatusInfo,
};
use droidlite_vmm::QemuHeadlessBackend;

#[derive(Debug, Parser)]
#[command(
    name = "droidlite",
    version,
    about = "Lightweight Rust host & viewer for stripped AOSP 13 x86_64"
)]
pub struct Cli {
    #[arg(long, value_name = "FILE")]
    pub screenshot: Option<PathBuf>,

    #[arg(long, default_value = "default")]
    pub instance: String,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Prepare instance directories, verify base image SHA-256, and create userdata overlay.
    Init {
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Run preflight checks, boot QEMU headless, connect ADB, and launch the viewer.
    Start {
        #[arg(long)]
        quick_boot: bool,
        #[arg(long)]
        cold: bool,
        #[arg(long)]
        ram: Option<u32>,
        #[arg(long)]
        res: Option<String>,
        #[arg(long)]
        allow_slow_tcg: bool,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 6_000_000)]
        bitrate: u32,
        #[arg(long)]
        scrcpy_jar: Option<PathBuf>,
        #[arg(long)]
        reverse: Vec<u16>,
        #[arg(long)]
        no_viewer: bool,
    },
    /// Auto-start DroidLite if needed, stream live video, and run `flutter run` with hot reload.
    #[command(visible_alias = "run")]
    FlutterRun {
        #[arg(long)]
        project_dir: Option<PathBuf>,
        #[arg(long)]
        reverse: Vec<u16>,
        #[arg(long)]
        allow_slow_tcg: bool,
        #[arg(long)]
        scrcpy_jar: Option<PathBuf>,
        #[arg(last = true)]
        flutter_args: Vec<String>,
    },
    /// Install an APK into the running instance via adb install -r -t.
    Install { apk_path: PathBuf },
    /// Disconnect ADB, optionally save a snapshot, and stop QEMU cleanly.
    Stop,
    /// Wipe userdata.qcow2 and snapshot metadata, then recreate a fresh overlay.
    Reset {
        #[arg(long)]
        yes: bool,
    },
    /// Check host readiness (hypervisor, RAM, disk, adb, flutter, base image, lockfile).
    Doctor,
    /// Check GitHub Releases for a newer DroidLite version and update online without reinstalling.
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        repo: Option<String>,
    },
    /// Download scrcpy-server, detect/install QEMU, and locate Android 13 x86_64 base image.
    Setup,
    /// Request OS elevation (pkexec/UAC) to turn on KVM on Linux or WHPX on Windows.
    EnableAccel,
}

pub fn find_qemu_binary(data_root: &Path) -> Option<PathBuf> {
    find_qemu_binary_in(data_root, &discover_sdk_roots())
}

pub fn which_in_path_pub(name: &str) -> Option<PathBuf> {
    which_in_path(name)
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn load_or_default_config(paths: &AppPaths, instance: &str) -> InstanceConfig {
    if paths.config_path.exists() {
        InstanceConfig::load(&paths.config_path).unwrap_or_else(|_| InstanceConfig::default_for(instance))
    } else {
        InstanceConfig::default_for(instance)
    }
}

fn build_status_info(paths: &AppPaths, cfg: &InstanceConfig, probe: &SystemHostProbe) -> ViewerStatusInfo {
    let accel_ready = match probe.target_os() {
        TargetOs::Linux => probe.has_kvm(),
        TargetOs::Windows => probe.has_whpx(),
    };
    let os_name = match probe.target_os() {
        TargetOs::Linux => "Linux",
        TargetOs::Windows => "Windows",
    };
    let accel_name = match probe.target_os() {
        TargetOs::Linux => if accel_ready { "KVM ready" } else { "KVM missing" },
        TargetOs::Windows => if accel_ready { "WHPX ready" } else { "WHPX missing" },
    };
    let sdk_roots = discover_sdk_roots();
    let has_upstream_qemu = find_qemu_binary(&paths.data_root).is_some();
    let has_sdk_emu = find_sdk_emulator_binary(&sdk_roots).is_some();
    let qemu_ready = has_upstream_qemu || has_sdk_emu;
    let image_ready = find_base_image(paths).is_some();
    let adb_path = find_adb_binary(None).ok();
    let adb_ready = adb_path.is_some();
    let flutter_ready = find_flutter_binary(None).is_ok();
    let ffmpeg_ready = find_ffmpeg_binary().is_some();
    let scrcpy_ready = find_scrcpy_server_jar(&paths.data_root).is_some();
    let free_ram = probe.free_ram_mb();
    let free_disk = probe.free_disk_mb(&paths.instance_dir);
    let gpu_label = match cfg.gpu_mode {
        droidlite_core::GpuMode::Hardware3d => "hardware3d",
        droidlite_core::GpuMode::Software2d => "software2d",
    };
    let stream_label = match (ffmpeg_ready, scrcpy_ready) {
        (true, true) => "60 FPS H.264 ready".to_string(),
        (true, false) => "ffmpeg OK  scrcpy missing".to_string(),
        (false, true) => "scrcpy OK  ffmpeg missing".to_string(),
        (false, false) => "install ffmpeg + scrcpy".to_string(),
    };
    let (vm_state_label, setup_hint) = match (accel_ready, qemu_ready, image_ready) {
        (false, _, _) => (
            "WHPX/KVM disabled".to_string(),
            "Click button to enable KVM/WHPX".to_string(),
        ),
        (true, false, false) => (
            "Need QEMU + Android image".to_string(),
            "Click Auto Setup to install tools".to_string(),
        ),
        (true, false, true) => (
            "Need QEMU binary".to_string(),
            "Click Auto Setup to install QEMU".to_string(),
        ),
        (true, true, false) => (
            "Need Android 13 image".to_string(),
            "Install system.img via SDK/setup".to_string(),
        ),
        (true, true, true) if free_ram < 1536 => (
            format!("Low free RAM ({free_ram} MB)"),
            "Close apps so >=1536 MB is free".to_string(),
        ),
        (true, true, true) => (
            "Ready to boot Android VM".to_string(),
            "Click Start VM for Flutter devices".to_string(),
        ),
    };

    ViewerStatusInfo {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        is_windows: cfg!(target_os = "windows"),
        accel_ready,
        qemu_ready,
        image_ready,
        vm_running: false,
        adb_ready,
        ffmpeg_ready,
        scrcpy_ready,
        hypervisor_label: format!("{os_name}  {accel_name}"),
        host_resources_label: format!("{free_ram} MB RAM  {free_disk} MB disk"),
        instance_label: format!("{}  {} vCPU  {} MB", cfg.name, cfg.vcpus, cfg.ram_mb),
        display_gpu_label: format!("{}  {}", cfg.display, gpu_label),
        adb_label: format!(
            "127.0.0.1:{}  {}",
            cfg.adb_port,
            if adb_ready { "not connected" } else { "adb missing" }
        ),
        flutter_label: if flutter_ready {
            "flutter CLI ready (VM stopped)".to_string()
        } else {
            "flutter CLI not installed".to_string()
        },
        stream_label,
        vm_state_label,
        setup_hint,
        default_download_dir: paths.data_root.to_string_lossy().into_owned(),
        setup_phase: SetupPhase::Idle,
        setup_logs: Vec::new(),
    }
}

fn make_real_app_for(paths: &AppPaths) -> DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe> {
    let adb_bin = find_adb_binary(None).unwrap_or_else(|_| {
        PathBuf::from(if cfg!(target_os = "windows") { "adb.exe" } else { "adb" })
    });
    let flutter_bin = find_flutter_binary(None).ok();
    let mut app = DroidLiteApp::new(
        QemuHeadlessBackend::new(),
        AdbClient::new(adb_bin, OsCommandRunner),
        SystemHostProbe,
    )
    .with_flutter_bin(flutter_bin);
    if let Some(qemu) = find_qemu_binary(&paths.data_root) {
        app = app.with_qemu_bin(qemu);
    }
    if let Some(img) = find_base_image(paths) {
        app = app.with_base_image(img);
    }
    app
}

fn make_real_app() -> DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe> {
    match AppPaths::resolve("default") {
        Ok(p) => make_real_app_for(&p),
        Err(_) => {
            let adb_bin = find_adb_binary(None).unwrap_or_else(|_| {
                PathBuf::from(if cfg!(target_os = "windows") { "adb.exe" } else { "adb" })
            });
            DroidLiteApp::new(
                QemuHeadlessBackend::new(),
                AdbClient::new(adb_bin, OsCommandRunner),
                SystemHostProbe,
            )
            .with_flutter_bin(find_flutter_binary(None).ok())
        }
    }
}

pub fn run_from_env() -> i32 {
    if let Ok(exe) = std::env::current_exe() {
        cleanup_old_binary_backup(&exe);
    }
    let cli = Cli::parse();
    let paths = match AppPaths::resolve(&cli.instance) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut cfg = load_or_default_config(&paths, &cli.instance);

    match cli.command {
        None => {
            let probe = SystemHostProbe;
            let status = build_status_info(&paths, &cfg, &probe);
            let live_status = Arc::new(Mutex::new(status.clone()));
            let update_notification = Arc::new(Mutex::new(UpdateNotification::None));
            let pending_update: Arc<Mutex<Option<UpdateInfo>>> = Arc::new(Mutex::new(None));
            let interactive = cli.screenshot.is_none();

            let auto_app: Arc<Mutex<Option<DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe>>>> =
                Arc::new(Mutex::new(None));
            let sdk_emu_holder: Arc<Mutex<Option<SdkEmulatorProcess>>> =
                Arc::new(Mutex::new(None));
            let setup_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let active_stream: Option<Arc<ScrcpyStreamHandle>> = None;
            let stream_slot: Arc<Mutex<Option<Arc<ScrcpyStreamHandle>>>> =
                Arc::new(Mutex::new(None));
            let active_serial_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let _scrcpy_proc_holder: Arc<Mutex<Option<ScrcpyServerProcess>>> =
                Arc::new(Mutex::new(None));
            let session_logger: Option<Arc<SessionLogger>> = if interactive {
                SessionLogger::create_in(&paths.logs_dir).ok().map(Arc::new)
            } else {
                None
            };

            if interactive {
                if let Some(ref logger) = session_logger {
                    let exe_str = std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "<unknown>".to_string());
                    let host_cpus = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(0);
                    let gpu_env = std::env::var("DROIDLITE_SDK_GPU")
                        .unwrap_or_else(|_| "<unset>".to_string());
                    logger.log(&format!(
                        "[SESSION] DroidLite v{} os={:?} exe={}",
                        env!("CARGO_PKG_VERSION"),
                        TargetOs::current(),
                        exe_str
                    ));
                    logger.log(&format!(
                        "[SESSION] data_root={} logs_dir={}",
                        paths.data_root.display(),
                        paths.logs_dir.display()
                    ));
                    logger.log(&format!(
                        "[SESSION] host_free_ram_mb={} host_cpus={} DROIDLITE_SDK_GPU={}",
                        probe.free_ram_mb(),
                        host_cpus,
                        gpu_env
                    ));
                    logger.log(&format!(
                        "[SESSION] cfg ram_mb={} vcpus={} display={} gpu_mode={:?} adb_port={} stream_port={}",
                        cfg.ram_mb,
                        cfg.vcpus,
                        cfg.display,
                        cfg.gpu_mode,
                        cfg.adb_port,
                        cfg.stream_port
                    ));
                    log_line(
                        &live_status,
                        None,
                        &format!("[LOG] {}", logger.session_log_path().display()),
                    );
                }

                // 1) Background GitHub Releases update checker (online notification reminder).
                let upd_cfg = UpdateConfig::load_or_default(&paths.data_root.join("update.toml"));
                if upd_cfg.check_on_startup {
                    let note_bg = Arc::clone(&update_notification);
                    let info_bg = Arc::clone(&pending_update);
                    let repo = upd_cfg.repo.clone();
                    let logger_upd = session_logger.clone();
                    std::thread::spawn(move || {
                        if let Some(ref l) = logger_upd {
                            l.log(&format!(
                                "[UPDATE] checking {repo} (current v{})",
                                env!("CARGO_PKG_VERSION")
                            ));
                        }
                        match check_for_update(
                            &OsCurlHttpClient,
                            &repo,
                            env!("CARGO_PKG_VERSION"),
                            TargetOs::current(),
                        ) {
                            Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                                if let Some(ref l) = logger_upd {
                                    l.log(&format!(
                                        "[UPDATE] available v{} -> v{} ({})",
                                        info.current_version, info.latest_version, info.asset_name
                                    ));
                                }
                                let summary = info
                                    .release_notes
                                    .lines()
                                    .next()
                                    .unwrap_or("New release available on GitHub")
                                    .to_string();
                                let latest = info.latest_version.clone();
                                if let Ok(mut slot) = info_bg.lock() {
                                    *slot = Some(info);
                                }
                                if let Ok(mut note) = note_bg.lock() {
                                    *note = UpdateNotification::Available {
                                        latest_version: latest,
                                        summary,
                                    };
                                }
                            }
                            Ok(UpdateCheckResult::UpToDate { current_version }) => {
                                if let Some(ref l) = logger_upd {
                                    l.log(&format!("[UPDATE] up to date (v{current_version})"));
                                }
                            }
                            Err(e) => {
                                if let Some(ref l) = logger_upd {
                                    l.log(&format!("[UPDATE] check failed: {e}"));
                                }
                            }
                        }
                    });
                }

                // 2) Auto-connect shared Android SDK ADB server (and auto-boot VM if ready) so
                // `flutter devices` detects it automatically AND live video attaches dynamically.
                let paths_bg = paths.clone();
                let cfg_bg = cfg.clone();
                let status_bg = Arc::clone(&live_status);
                let app_bg = Arc::clone(&auto_app);
                let scrcpy_bg = Arc::clone(&_scrcpy_proc_holder);
                let slot_bg = Arc::clone(&stream_slot);
                let serial_bg = Arc::clone(&active_serial_slot);
                let busy_bg = Arc::clone(&setup_busy);
                let emu_bg = Arc::clone(&sdk_emu_holder);
                let logger_bg = session_logger.clone();
                std::thread::spawn(move || {
                    try_connect_or_boot_vm(
                        paths_bg,
                        cfg_bg,
                        status_bg,
                        app_bg,
                        emu_bg,
                        scrcpy_bg,
                        slot_bg,
                        serial_bg,
                        busy_bg,
                        logger_bg,
                        false,
                    );
                });
            }

            let decoder = match DecoderChain::new(vec![Box::new(SoftwareFallbackDecoder)]) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let display_cfg = DisplayConfig {
                serial: format!("127.0.0.1:{}", cfg.adb_port),
                stream_port: cfg.stream_port,
                ..DisplayConfig::default()
            };
            let opts = ViewerOptions {
                screenshot_path: cli.screenshot,
                screenshot_frames: 120,
                status,
                stream: active_stream,
                stream_slot: if interactive {
                    Some(Arc::clone(&stream_slot))
                } else {
                    None
                },
                live_status: if interactive { Some(Arc::clone(&live_status)) } else { None },
                update_notification: if interactive {
                    Some(Arc::clone(&update_notification))
                } else {
                    None
                },
            };

            let updates_dir = paths.data_root.join("updates");
            let note_on_click = Arc::clone(&update_notification);
            let info_on_click = Arc::clone(&pending_update);
            let serial_drop = format!("127.0.0.1:{}", cfg.adb_port);
            let paths_setup = paths.clone();
            let cfg_setup = cfg.clone();
            let status_setup = Arc::clone(&live_status);
            let app_setup = Arc::clone(&auto_app);
            let emu_setup = Arc::clone(&sdk_emu_holder);
            let scrcpy_setup = Arc::clone(&_scrcpy_proc_holder);
            let slot_setup = Arc::clone(&stream_slot);
            let serial_setup = Arc::clone(&active_serial_slot);
            let serial_ctrl = Arc::clone(&active_serial_slot);
            let slot_ctrl = Arc::clone(&stream_slot);
            let busy_setup = Arc::clone(&setup_busy);
            let logger_ev = session_logger.clone();
            let viewer_res = run_viewer_with_options(
                display_cfg,
                decoder,
                opts,
                Box::new(move |ev: ViewerEvent| match ev {
                    ViewerEvent::DropApk(ref path) => {
                        if let Ok(adb_bin) = find_adb_binary(None) {
                            let target = serial_ctrl
                                .lock()
                                .ok()
                                .and_then(|g| g.clone())
                                .unwrap_or_else(|| serial_drop.clone());
                            let client = AdbClient::new(adb_bin, OsCommandRunner);
                            let _ = client.install_apk(&target, Path::new(path));
                        }
                    }
                    ViewerEvent::Control(ref msg) => {
                        // Fallback input injection via `adb shell input` when scrcpy control isn't connected.
                        // When scrcpy control is live, viewer.rs already dispatched this control message.
                        let scrcpy_live = slot_ctrl
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(|h| h.is_control_connected()))
                            .unwrap_or(false);
                        if !scrcpy_live {
                            if let Some(target) = serial_ctrl.lock().ok().and_then(|g| g.clone()) {
                                let maybe_args = match msg {
                                    ControlMessage::Touch {
                                        action: TouchAction::Down,
                                        x,
                                        y,
                                        ..
                                    } => Some(vec![
                                        "input".to_string(),
                                        "tap".to_string(),
                                        x.to_string(),
                                        y.to_string(),
                                    ]),
                                    ControlMessage::Keycode {
                                        keycode,
                                        down: true,
                                    } => Some(vec![
                                        "input".to_string(),
                                        "keyevent".to_string(),
                                        keycode.to_string(),
                                    ]),
                                    _ => None,
                                };
                                if let (Some(args), Ok(adb_bin)) = (maybe_args, find_adb_binary(None)) {
                                    std::thread::spawn(move || {
                                        let mut cmd = std::process::Command::new(adb_bin);
                                        #[cfg(windows)]
                                        {
                                            use std::os::windows::process::CommandExt;
                                            cmd.creation_flags(0x08000000);
                                        }
                                        cmd.arg("-s").arg(target).arg("shell").args(args);
                                        let _ = cmd.output();
                                    });
                                }
                            }
                        }
                    }
                    ViewerEvent::RunSetupOrStart => {
                        let p = paths_setup.clone();
                        let c = cfg_setup.clone();
                        let st = Arc::clone(&status_setup);
                        let ap = Arc::clone(&app_setup);
                        let em = Arc::clone(&emu_setup);
                        let sc = Arc::clone(&scrcpy_setup);
                        let sl = Arc::clone(&slot_setup);
                        let sr = Arc::clone(&serial_setup);
                        let bs = Arc::clone(&busy_setup);
                        let lg = logger_ev.clone();
                        std::thread::spawn(move || {
                            try_connect_or_boot_vm(p, c, st, ap, em, sc, sl, sr, bs, lg, true);
                        });
                    }
                    ViewerEvent::EnableAccelOnly => {
                        let p = paths_setup.clone();
                        let c = cfg_setup.clone();
                        let st = Arc::clone(&status_setup);
                        let bs = Arc::clone(&busy_setup);
                        let lg = logger_ev.clone();
                        std::thread::spawn(move || {
                            run_enable_accel_only(p, c, st, bs, lg);
                        });
                    }
                    ViewerEvent::InstallUpdate => {
                        let maybe_info = info_on_click.lock().ok().and_then(|g| g.clone());
                        if let Some(info) = maybe_info {
                            let note_done = Arc::clone(&note_on_click);
                            let upd_dir = updates_dir.clone();
                            let lg = logger_ev.clone();
                            std::thread::spawn(move || {
                                let mut upd_log = String::new();
                                let start_line = format!(
                                    "[UPDATE] installing v{} -> v{} ({})",
                                    info.current_version, info.latest_version, info.asset_name
                                );
                                upd_log.push_str(&start_line);
                                upd_log.push('\n');
                                if let Some(ref l) = lg {
                                    l.log(&start_line);
                                }
                                let res = std::env::current_exe()
                                    .map_err(|e| droidlite_core::CoreError::Io(e.to_string()))
                                    .and_then(|exe| {
                                        download_and_apply_update(
                                            &OsCurlHttpClient,
                                            &info,
                                            &upd_dir,
                                            &exe,
                                            TargetOs::current(),
                                        )
                                    });
                                let end_line = match &res {
                                    Ok(path) => format!(
                                        "[UPDATE] installed v{} at {}",
                                        info.latest_version,
                                        path.display()
                                    ),
                                    Err(e) => format!("[UPDATE] install failed: {e}"),
                                };
                                upd_log.push_str(&end_line);
                                upd_log.push('\n');
                                if let Some(ref l) = lg {
                                    l.log(&end_line);
                                    let _ = l.write_artifact("update.log", &upd_log);
                                }
                                if let Ok(mut note) = note_done.lock() {
                                    *note = match res {
                                        Ok(_) => UpdateNotification::InstalledRestartReady {
                                            version: info.latest_version,
                                        },
                                        Err(e) => UpdateNotification::Error(e.to_string()),
                                    };
                                }
                            });
                        }
                    }
                    _ => {}
                }),
            );
            if let Ok(mut slot) = sdk_emu_holder.lock() {
                if let Some(mut emu) = slot.take() {
                    let adb_bin = find_adb_binary(None).ok();
                    emu.stop_gracefully(adb_bin.as_deref());
                }
            }
            if let Ok(mut slot) = auto_app.lock() {
                if let Some(mut instance) = slot.take() {
                    let _ = instance.stop(&paths, None);
                }
            }
            if let Err(e) = viewer_res {
                eprintln!("error: {e}");
                return 1;
            }
            0
        }
        Some(Command::Init { manifest }) => {
            let parsed_manifest = if let Some(path) = manifest {
                match std::fs::read_to_string(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|s| toml::from_str::<ImageManifest>(&s).map_err(|e| e.to_string()))
                {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("error: failed to load manifest {}: {e}", path.display());
                        return 1;
                    }
                }
            } else {
                ImageManifest {
                    version: "aosp13-v1".to_string(),
                    android_api: 33,
                    arch: "x86_64".to_string(),
                    files: Vec::new(),
                }
            };
            let app = make_real_app();
            match app.init(&paths, &parsed_manifest) {
                Ok(()) => {
                    println!("Initialized DroidLite instance at {}", paths.instance_dir.display());
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some(Command::Start {
            quick_boot,
            cold,
            ram,
            res,
            allow_slow_tcg,
            fps,
            bitrate,
            scrcpy_jar,
            reverse,
            no_viewer,
        }) => {
            if let Some(mb) = ram {
                cfg.ram_mb = mb;
            }
            if let Some(ref r) = res {
                match DisplaySpec::parse(r) {
                    Ok(spec) => cfg.display = spec,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return 1;
                    }
                }
            }
            let cli_logger = SessionLogger::create_in(&paths.logs_dir).ok();
            let app = Arc::new(Mutex::new(make_real_app()));
            {
                let mut guard = app.lock().unwrap();
                let _ = guard.cleanup_stale_adb(cfg.adb_port);
                if let Some(ref l) = cli_logger {
                    l.log(&format!(
                        "[CLI] start ram={} vcpus={} display={} adb_port={}",
                        cfg.ram_mb, cfg.vcpus, cfg.display, cfg.adb_port
                    ));
                }
                if let Err(e) = guard.start(&paths, &cfg, quick_boot, cold, allow_slow_tcg) {
                    if let Some(ref l) = cli_logger {
                        l.log(&format!("[ERR] start failed: {e}"));
                    }
                    eprintln!("error: {e}");
                    return 1;
                }
                if let Err(e) = guard.prepare_flutter_session(&cfg, &reverse) {
                    if let Some(ref l) = cli_logger {
                        l.log(&format!("[WARN] flutter tuning incomplete: {e}"));
                    }
                    eprintln!("WARN: flutter tuning step incomplete: {e}");
                }
            }
            let app_sig = Arc::clone(&app);
            let paths_sig = paths.clone();
            let _ = ctrlc::set_handler(move || {
                if let Ok(mut guard) = app_sig.lock() {
                    let _ = guard.stop(&paths_sig, None);
                }
                std::process::exit(0);
            });

            let serial = format!("127.0.0.1:{}", cfg.adb_port);
            println!("Ready! Run: flutter run -d {serial} --no-enable-impeller");

            let start_jar = scrcpy_jar
                .clone()
                .or_else(|| find_scrcpy_server_jar(&paths.data_root));
            let (_scrcpy_proc, stream_handle) = start_jar
                .map(|jar_path| {
                    let stream_cfg = DisplayConfig {
                        serial: serial.clone(),
                        stream_port: cfg.stream_port,
                        max_size: cfg.display.width.max(cfg.display.height).max(1280),
                        bit_rate: bitrate,
                        max_fps: fps,
                        server_jar: jar_path,
                    };
                    start_live_stream_with_config(&stream_cfg)
                })
                .unwrap_or((None, None));

            if no_viewer {
                println!("Running headless (--no-viewer). Press Ctrl-C to stop.");
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }

            let probe = SystemHostProbe;
            let status = build_status_info(&paths, &cfg, &probe);
            let decoder = build_default_decoder_chain(cfg.display.width, cfg.display.height);
            let display_cfg = DisplayConfig {
                serial: serial.clone(),
                stream_port: cfg.stream_port,
                max_fps: fps,
                bit_rate: bitrate,
                ..DisplayConfig::default()
            };
            let opts = ViewerOptions {
                screenshot_path: cli.screenshot,
                screenshot_frames: 120,
                status,
                stream: stream_handle,
                stream_slot: None,
                live_status: None,
                update_notification: None,
            };
            let adb_for_drop = find_adb_binary(None).ok();
            let viewer_res = run_viewer_with_options(
                display_cfg,
                decoder,
                opts,
                Box::new(move |ev| {
                    if let ViewerEvent::DropApk(ref path) = ev {
                        if let Some(ref adb_bin) = adb_for_drop {
                            let client = AdbClient::new(adb_bin.clone(), OsCommandRunner);
                            let _ = client.install_apk(&serial, Path::new(path));
                        }
                    }
                }),
            );
            let save_tag = if quick_boot { Some("qb1") } else { None };
            if let Ok(mut guard) = app.lock() {
                let _ = guard.stop(&paths, save_tag);
            }
            if let Err(e) = viewer_res {
                eprintln!("error: {e}");
                return 1;
            }
            0
        }
        Some(Command::FlutterRun {
            project_dir,
            reverse,
            allow_slow_tcg,
            scrcpy_jar,
            flutter_args,
        }) => {
            let flutter_bin = match find_flutter_binary(None) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            let serial = format!("127.0.0.1:{}", cfg.adb_port);
            let adb_ready = find_adb_binary(None).ok().and_then(|bin| {
                let c = AdbClient::new(bin, OsCommandRunner);
                c.device_state(&serial).ok()
            }) == Some(AdbDeviceState::Device);

            let cli_logger = SessionLogger::create_in(&paths.logs_dir).ok();
            let app = Arc::new(Mutex::new(make_real_app()));
            let mut started_vm = false;
            if !adb_ready {
                let mut guard = app.lock().unwrap();
                let _ = guard.cleanup_stale_adb(cfg.adb_port);
                if let Some(ref l) = cli_logger {
                    l.log(&format!(
                        "[CLI] flutter-run start ram={} vcpus={} display={} serial={serial}",
                        cfg.ram_mb, cfg.vcpus, cfg.display
                    ));
                }
                if let Err(e) = guard.start(&paths, &cfg, false, false, allow_slow_tcg) {
                    if let Some(ref l) = cli_logger {
                        l.log(&format!("[ERR] flutter-run start failed: {e}"));
                    }
                    eprintln!("error: {e}");
                    return 1;
                }
                if let Err(e) = guard.prepare_flutter_session(&cfg, &reverse) {
                    if let Some(ref l) = cli_logger {
                        l.log(&format!("[WARN] flutter tuning incomplete: {e}"));
                    }
                    eprintln!("WARN: flutter tuning step incomplete: {e}");
                }
                started_vm = true;
            }

            let flutter_jar = scrcpy_jar
                .clone()
                .or_else(|| find_scrcpy_server_jar(&paths.data_root));
            let display_cfg = build_flutter_run_stream_config(
                &serial,
                cfg.stream_port,
                flutter_jar
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("scrcpy-server.jar")),
            );
            let (_scrcpy_proc, stream_handle) = if flutter_jar.is_some() {
                start_live_stream_with_config(&display_cfg)
            } else {
                (None, None)
            };

            // Spawn `flutter run -d <serial> --no-enable-impeller` with inherited stdio for Hot Reload (r/R).
            let run_args = build_flutter_emulator_run_args(&serial, &flutter_args);
            let mut flutter_cmd = std::process::Command::new(&flutter_bin);
            flutter_cmd.args(&run_args);
            if let Some(dir) = project_dir {
                flutter_cmd.current_dir(dir);
            }
            let mut flutter_child = match flutter_cmd.spawn() {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("error: failed to launch flutter run: {e}");
                    if started_vm {
                        if let Ok(mut guard) = app.lock() {
                            let _ = guard.stop(&paths, None);
                        }
                    }
                    return 1;
                }
            };

            let probe = SystemHostProbe;
            let status = build_status_info(&paths, &cfg, &probe);
            let decoder = build_default_decoder_chain(cfg.display.width, cfg.display.height);
            let opts = ViewerOptions {
                screenshot_path: cli.screenshot,
                screenshot_frames: 120,
                status,
                stream: stream_handle,
                stream_slot: None,
                live_status: None,
                update_notification: None,
            };
            let viewer_res = run_viewer_with_options(
                display_cfg,
                decoder,
                opts,
                Box::new(|_ev: ViewerEvent| {}),
            );
            if let Some(mut child) = flutter_child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if started_vm {
                if let Ok(mut guard) = app.lock() {
                    let _ = guard.stop(&paths, None);
                }
            }
            if let Err(e) = viewer_res {
                eprintln!("error: {e}");
                return 1;
            }
            0
        }
        Some(Command::Install { apk_path }) => {
            let app = make_real_app();
            match app.install(&paths, &apk_path) {
                Ok(()) => {
                    println!("Installed {}", apk_path.display());
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some(Command::Stop) => {
            let mut app = make_real_app();
            match app.stop(&paths, None) {
                Ok(()) => {
                    println!("Stopped instance '{}'", cli.instance);
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some(Command::Reset { yes }) => {
            let mut app = make_real_app();
            match app.reset(&paths, &cfg, yes) {
                Ok(()) => {
                    println!("Reset overlay for instance '{}'", cli.instance);
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some(Command::Doctor) => {
            let app = make_real_app();
            let checks = app.doctor(&paths, &cfg);
            for check in checks {
                let badge = if check.ok { "OK" } else { "WARN" };
                println!("[{badge:4}] {:16} {}", check.name, check.detail);
            }
            0
        }
        Some(Command::Update { check, repo }) => {
            let upd_logger = SessionLogger::create_in(&paths.logs_dir).ok();
            let cfg_path = paths.data_root.join("update.toml");
            let mut upd_cfg = UpdateConfig::load_or_default(&cfg_path);
            if let Some(r) = repo {
                upd_cfg.repo = r;
                let _ = upd_cfg.save(&cfg_path);
            }
            if let Some(ref l) = upd_logger {
                l.log(&format!(
                    "[UPDATE] cli check repo={} current=v{} check_only={check}",
                    upd_cfg.repo,
                    env!("CARGO_PKG_VERSION")
                ));
            }
            match check_for_update(
                &OsCurlHttpClient,
                &upd_cfg.repo,
                env!("CARGO_PKG_VERSION"),
                TargetOs::current(),
            ) {
                Ok(UpdateCheckResult::UpToDate { current_version }) => {
                    if let Some(ref l) = upd_logger {
                        l.log(&format!("[UPDATE] up to date (v{current_version})"));
                    }
                    println!("DroidLite v{current_version} is already up to date ({}).", upd_cfg.repo);
                    0
                }
                Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                    let msg = format!(
                        "Update available: v{} -> v{} ({})",
                        info.current_version, info.latest_version, info.asset_name
                    );
                    if let Some(ref l) = upd_logger {
                        l.log(&format!("[UPDATE] {msg}"));
                    }
                    println!("{msg}");
                    if check {
                        println!("Run `droidlite update` to download and install automatically.");
                        return 0;
                    }
                    if let Some(ref l) = upd_logger {
                        println!("Log file: {}", l.session_log_path().display());
                    }
                    let exe = match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
                            if let Some(ref l) = upd_logger {
                                l.log(&format!("[UPDATE] current_exe failed: {e}"));
                            }
                            eprintln!("error: failed to locate current executable: {e}");
                            return 1;
                        }
                    };
                    match download_and_apply_update(
                        &OsCurlHttpClient,
                        &info,
                        &paths.data_root.join("updates"),
                        &exe,
                        TargetOs::current(),
                    ) {
                        Ok(path) => {
                            let done_msg = format!(
                                "Updated {} to v{}. Restart DroidLite to use the new version.",
                                path.display(),
                                info.latest_version
                            );
                            if let Some(ref l) = upd_logger {
                                l.log(&format!("[UPDATE] {done_msg}"));
                                let _ = l.write_artifact("update.log", &format!("{msg}\n{done_msg}\n"));
                            }
                            println!("{done_msg}");
                            0
                        }
                        Err(e) => {
                            let err_msg = format!("update failed: {e}");
                            if let Some(ref l) = upd_logger {
                                l.log(&format!("[UPDATE] {err_msg}"));
                                let _ = l.write_artifact("update.log", &format!("{msg}\n{err_msg}\n"));
                            }
                            eprintln!("error: {err_msg}");
                            1
                        }
                    }
                }
                Err(e) => {
                    if let Some(ref l) = upd_logger {
                        l.log(&format!("[UPDATE] check failed: {e}"));
                    }
                    eprintln!("error: update check failed for '{}': {e}", upd_cfg.repo);
                    1
                }
            }
        }
        Some(Command::Setup) => {
            match run_auto_setup(&paths, &mut |msg| println!("[setup] {msg}")) {
                Ok(summary) => {
                    for note in summary.notes {
                        println!(" - {note}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some(Command::EnableAccel) => {
            match try_enable_hardware_accel(&mut |msg| println!("[accel] {msg}")) {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
    }
}

struct BusyGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn log_line(
    status_arc: &Arc<Mutex<ViewerStatusInfo>>,
    logger: Option<&SessionLogger>,
    line: &str,
) {
    if let Some(l) = logger {
        l.log(line);
    }
    if let Ok(mut st) = status_arc.lock() {
        st.push_log(line);
    }
}

fn push_phase_log(
    status_arc: &Arc<Mutex<ViewerStatusInfo>>,
    logger: Option<&SessionLogger>,
    line: &str,
) {
    if let Some(l) = logger {
        l.log(line);
    }
    if let Ok(mut st) = status_arc.lock() {
        let upper = line.to_ascii_uppercase();
        for (prefix, step) in [
            ("[1/5]", 1u8),
            ("[2/5]", 2u8),
            ("[3/5]", 3u8),
            ("[4/5]", 4u8),
            ("[5/5]", 5u8),
        ] {
            if let Some(rest) = upper.strip_prefix(prefix) {
                st.setup_phase = SetupPhase::Running {
                    step,
                    total: 5,
                    progress_pct: None,
                    current_action: rest.trim().to_string(),
                    download_target: None,
                };
                st.push_log(line);
                return;
            }
        }

        if let Some(dest) = line.strip_prefix("[TO]").map(str::trim) {
            if let SetupPhase::Running {
                download_target, ..
            } = &mut st.setup_phase
            {
                *download_target = Some(dest.to_string());
            }
            st.push_log(line);
            return;
        }

        if let Some(pct) = parse_percent_from_line(line) {
            if let SetupPhase::Running { progress_pct, .. } = &mut st.setup_phase {
                *progress_pct = Some(pct);
            }
            st.push_or_update_progress_log(format!("[PROG] {pct}% - {line}"), true);
            return;
        }

        st.push_log(line);
    }
}

fn run_enable_accel_only(
    paths: AppPaths,
    cfg: InstanceConfig,
    status_arc: Arc<Mutex<ViewerStatusInfo>>,
    busy_flag: Arc<std::sync::atomic::AtomicBool>,
    logger: Option<Arc<SessionLogger>>,
) {
    if busy_flag
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let _busy_guard = BusyGuard(busy_flag);

    if let Ok(mut st) = status_arc.lock() {
        st.setup_logs.clear();
        st.setup_phase = SetupPhase::Running {
            step: 1,
            total: 1,
            progress_pct: None,
            current_action: "Checking / enabling KVM or WHPX...".to_string(),
            download_target: None,
        };
        st.push_log("[RUN] CHECKING HARDWARE VIRTUALIZATION...");
    }
    if let Some(ref l) = logger {
        l.log("[RUN] CHECKING HARDWARE VIRTUALIZATION...");
    }

    let status_prog = Arc::clone(&status_arc);
    let logger_prog = logger.clone();
    let res = try_enable_hardware_accel(&mut |msg| {
        if let Some(ref l) = logger_prog {
            l.log(msg);
        }
        if let Ok(mut st) = status_prog.lock() {
            st.push_log(msg);
            st.vm_state_label = msg.to_string();
        }
    });

    let probe = SystemHostProbe;
    let refreshed = build_status_info(&paths, &cfg, &probe);
    if let Ok(mut st) = status_arc.lock() {
        let prev_logs = st.setup_logs.clone();
        *st = refreshed;
        st.setup_logs = prev_logs;
        match res {
            Ok(true) => {
                st.setup_phase = SetupPhase::Idle;
                st.push_log("[DONE] HARDWARE ACCEL READY!");
                if let Some(ref l) = logger {
                    l.log("[DONE] HARDWARE ACCEL READY!");
                }
            }
            Ok(false) => {
                let next_step = specific_accel_next_step();
                st.setup_phase = SetupPhase::ActionRequired {
                    next_step: next_step.to_string(),
                };
                st.setup_hint = next_step.to_string();
                st.push_log(format!("[NEXT] {next_step}"));
                if let Some(ref l) = logger {
                    l.log(&format!("[NEXT] {next_step}"));
                }
            }
            Err(e) => {
                st.push_log(format!("[ERR] {e}"));
                st.setup_phase = SetupPhase::ActionRequired {
                    next_step: "Check KVM/WHPX settings".to_string(),
                };
                if let Some(ref l) = logger {
                    l.log(&format!("[ERR] {e}"));
                }
            }
        }
    }
}

fn specific_accel_next_step() -> &'static str {
    if cfg!(target_os = "windows") {
        "Enable WHPX in Windows Features"
    } else {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let exists = Path::new("/dev/kvm").exists();
        let rw = SystemHostProbe.has_kvm();
        match diagnose_linux_kvm(&cpuinfo, exists, rw) {
            AccelDiagnosis::Ready => "KVM ready",
            AccelDiagnosis::HardwareUnsupported(_) => "Enable Intel VT-x/AMD-V in BIOS",
            AccelDiagnosis::NeedsLinuxKvmEnable { .. } => "Click ENABLE KVM button above",
            AccelDiagnosis::NeedsWindowsWhpxEnable => "Enable WHPX in Windows Features",
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_connect_or_boot_vm(
    paths: AppPaths,
    mut cfg: InstanceConfig,
    status_arc: Arc<Mutex<ViewerStatusInfo>>,
    app_arc: Arc<Mutex<Option<DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe>>>>,
    sdk_emu_arc: Arc<Mutex<Option<SdkEmulatorProcess>>>,
    scrcpy_arc: Arc<Mutex<Option<ScrcpyServerProcess>>>,
    stream_slot_arc: Arc<Mutex<Option<Arc<ScrcpyStreamHandle>>>>,
    active_serial_arc: Arc<Mutex<Option<String>>>,
    busy_flag: Arc<std::sync::atomic::AtomicBool>,
    logger: Option<Arc<SessionLogger>>,
    run_setup_first: bool,
) {
    if busy_flag
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let _busy_guard = BusyGuard(busy_flag);

    if run_setup_first {
        if let Ok(mut st) = status_arc.lock() {
            st.setup_logs.clear();
            st.setup_phase = SetupPhase::Running {
                step: 1,
                total: 5,
                progress_pct: None,
                current_action: "Starting auto-setup...".to_string(),
                download_target: Some(paths.data_root.to_string_lossy().into_owned()),
            };
            st.vm_state_label = "Running auto-setup...".to_string();
            st.push_log("[RUN] AUTO-SETUP STARTED - PLEASE WAIT");
        }
        if let Some(ref l) = logger {
            l.log("[RUN] AUTO-SETUP STARTED - PLEASE WAIT");
        }
        let status_prog = Arc::clone(&status_arc);
        let logger_prog = logger.clone();
        let res = run_auto_setup(&paths, &mut |msg| {
            push_phase_log(&status_prog, logger_prog.as_deref(), msg);
            if let Ok(mut st) = status_prog.lock() {
                st.vm_state_label = msg.to_string();
            }
        });
        let probe = SystemHostProbe;
        let refreshed = build_status_info(&paths, &cfg, &probe);
        if let Ok(mut st) = status_arc.lock() {
            let prev_logs = st.setup_logs.clone();
            let prev_phase = st.setup_phase.clone();
            *st = refreshed;
            st.setup_logs = prev_logs;
            st.setup_phase = prev_phase;
            if let Err(ref e) = res {
                st.push_log(format!("[ERR] {e}"));
                st.vm_state_label = e.clone();
                if let Some(ref l) = logger {
                    l.log(&format!("[ERR] {e}"));
                }
            }
        }
    }

    let Ok(adb_bin) = find_adb_binary(None) else {
        if let Ok(mut st) = status_arc.lock() {
            let msg = "Install Android SDK platform-tools";
            st.push_log("[WARN] ADB NOT FOUND");
            st.push_log(format!("[NEXT] {msg}"));
            st.push_log("[DONE] NOT READY YET");
            st.vm_state_label = "ADB not found".to_string();
            st.setup_phase = SetupPhase::ActionRequired {
                next_step: msg.to_string(),
            };
        }
        return;
    };

    let serial = format!("127.0.0.1:{}", cfg.adb_port);
    let adb = AdbClient::new(adb_bin.clone(), OsCommandRunner);
    let _ = adb.start_server();
    let _ = droidlite_adb::cleanup_stale_adb_endpoints(&adb, cfg.adb_port);

    let mut connected_serial = adb.list_devices().ok().and_then(|devs| {
        devs.into_iter()
            .find(|(_, state)| *state == AdbDeviceState::Device)
            .map(|(s, _)| s)
    });

    if connected_serial.is_none()
        && adb
            .connect_with_retry(cfg.adb_port, 2, std::time::Duration::from_millis(250))
            .ok()
            == Some(AdbDeviceState::Device)
    {
        connected_serial = Some(serial.clone());
    }

    if connected_serial.is_none() {
        let probe = SystemHostProbe;
        let sdk_roots = discover_sdk_roots();
        let upstream_qemu = find_qemu_binary(&paths.data_root);
        let sdk_emulator = find_sdk_emulator_binary(&sdk_roots);
        let base_img = find_base_image(&paths);
        let has_engine = upstream_qemu.is_some() || sdk_emulator.is_some();
        let has_img = base_img.is_some();
        let has_accel = match probe.target_os() {
            TargetOs::Linux => probe.has_kvm(),
            TargetOs::Windows => probe.has_whpx(),
        };
        if !has_engine || !has_img || !has_accel {
            let (state_lbl, next_step) = match (has_accel, has_engine, has_img) {
                (false, _, _) => {
                    let specific = specific_accel_next_step();
                    (specific, specific)
                }
                (_, false, false) => (
                    "Need QEMU + Android image",
                    "Install QEMU + Android 13 image",
                ),
                (_, false, true) => ("Need QEMU / SDK emulator", "Install QEMU or SDK Emulator"),
                (_, true, false) => (
                    "Need Android 13 image",
                    "Install Android 13 x86_64 image",
                ),
                _ => ("VM stopped", "Click Start Android VM"),
            };
            if let Ok(mut st) = status_arc.lock() {
                st.qemu_ready = has_engine;
                st.image_ready = has_img;
                st.accel_ready = has_accel;
                st.vm_state_label = state_lbl.to_string();
                st.setup_hint = next_step.to_string();
                if !has_accel && !cfg!(target_os = "windows") {
                    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
                    if matches!(
                        diagnose_linux_kvm(&cpuinfo, Path::new("/dev/kvm").exists(), false),
                        AccelDiagnosis::HardwareUnsupported(_)
                    ) {
                        st.push_log("[WARN] CPU VT-X/AMD-V OFF IN BIOS");
                    }
                }
                st.push_log(format!("[DONE] NOT READY: {state_lbl}"));
                st.push_log(format!("[NEXT] {next_step}"));
                st.setup_phase = SetupPhase::ActionRequired {
                    next_step: next_step.to_string(),
                };
            }
            return;
        }

        let free_ram = probe.free_ram_mb();

        // Prefer Android SDK's official headless `emulator.exe -no-window` when booting an
        // Android SDK system-image (avoids Qt5*AndroidEmu.dll / glib-2-vs11.dll popups completely).
        let img_path = base_img.unwrap();
        if let (Some(img_info), Some((_, emu_bin))) =
            (detect_sdk_image_info(&img_path, &sdk_roots), sdk_emulator)
        {
            let host_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2);
            let plan = compute_sdk_emulator_resources(cfg.ram_mb, cfg.vcpus, free_ram, host_cpus);
            let sdk_gpu = SdkGpuMode::from_env_or_gpu_mode(
                std::env::var("DROIDLITE_SDK_GPU").ok().as_deref(),
                cfg.gpu_mode,
            );
            push_phase_log(
                &status_arc,
                logger.as_deref(),
                &format!(
                    "[INFO] SDK RESOURCES: {} MB RAM, {} vCPU, {} MB HEAP, GPU={}",
                    plan.ram_mb,
                    plan.vcpus,
                    plan.vm_heap_mb,
                    sdk_gpu.as_flag()
                ),
            );
            if plan.low_ram_warning {
                push_phase_log(
                    &status_arc,
                    logger.as_deref(),
                    "[WARN] VERY LOW HOST RAM - SYSTEM UI MAY LAG",
                );
            }
            let base_spec = SdkAvdSpec {
                avd_name: format!("droidlite_{}", cfg.name),
                sdk_root: img_info.sdk_root,
                avd_home: paths.data_root.join("avd"),
                api_target: img_info.api_target,
                sysdir_rel: img_info.sysdir_rel,
                tag_id: img_info.tag_id,
                ram_mb: plan.ram_mb,
                vcpus: plan.vcpus,
                vm_heap_mb: plan.vm_heap_mb,
                gpu_mode: sdk_gpu,
                width: cfg.display.width,
                height: cfg.display.height,
                dpi: cfg.display.dpi,
                console_port: 5554,
                snapshot_mode: SdkSnapshotMode::ColdBootSaveReady,
            };
            let avd_dir = sdk_avd_dir(&base_spec);
            let fingerprint = base_spec.snapshot_fingerprint();
            let timeout_env = std::env::var("DROIDLITE_BOOT_TIMEOUT_SECS").ok();

            // Stop any stale emulator left from a prior attempt before spawning on port 5554.
            if let Ok(mut slot) = sdk_emu_arc.lock() {
                if let Some(mut old) = slot.take() {
                    old.stop_gracefully(Some(&adb_bin));
                }
            }
            if adb.list_devices().ok().is_some_and(|devs| {
                devs.iter()
                    .any(|(s, st)| s == "emulator-5554" && *st == AdbDeviceState::Offline)
            }) {
                log_line(
                    &status_arc,
                    logger.as_deref(),
                    "[WARN] CLEANING STALE OFFLINE emulator-5554",
                );
                let _ = adb.emu_command("emulator-5554", &["kill"]);
                std::thread::sleep(std::time::Duration::from_secs(1));
            }

            let mut modes_to_try = Vec::new();
            if sdk_snapshot_is_valid(&avd_dir, SDK_READY_SNAPSHOT_NAME, &fingerprint) {
                modes_to_try.push(SdkSnapshotMode::LoadNamed(
                    SDK_READY_SNAPSHOT_NAME.to_string(),
                ));
            }
            modes_to_try.push(SdkSnapshotMode::ColdBootSaveReady);

            let total_attempts = modes_to_try.len();
            for (attempt_idx, snapshot_mode) in modes_to_try.into_iter().enumerate() {
                let is_snapshot = matches!(snapshot_mode, SdkSnapshotMode::LoadNamed(_));
                let has_fallback = attempt_idx + 1 < total_attempts;
                let mut avd_spec = base_spec.clone();
                avd_spec.snapshot_mode = snapshot_mode;
                let boot_timeout_secs =
                    sdk_boot_timeout_secs(is_snapshot, timeout_env.as_deref());
                let poll_interval = if is_snapshot {
                    std::time::Duration::from_secs(1)
                } else {
                    std::time::Duration::from_secs(2)
                };
                let diag_interval = std::time::Duration::from_secs(15);

                if let Some(ref l) = logger {
                    l.log(&format!(
                        "[CMD] {} {}",
                        emu_bin.display(),
                        build_sdk_emulator_args(&avd_spec).join(" ")
                    ));
                }
                if let Ok(mut st) = status_arc.lock() {
                    let action = if is_snapshot {
                        "Quick booting from snapshot...".to_string()
                    } else {
                        format!("Booting SDK emulator ({} MB RAM)...", plan.ram_mb)
                    };
                    st.setup_phase = SetupPhase::Running {
                        step: 5,
                        total: 5,
                        progress_pct: Some(25),
                        current_action: action,
                        download_target: None,
                    };
                    st.vm_state_label = if is_snapshot {
                        "Quick booting Android...".to_string()
                    } else {
                        format!("Booting Android ({} MB RAM)...", plan.ram_mb)
                    };
                    st.push_log("[RUN] LAUNCHING HEADLESS ANDROID EMULATOR...");
                }
                if let Some(ref l) = logger {
                    l.log("[RUN] LAUNCHING HEADLESS ANDROID EMULATOR...");
                }
                let st_log = Arc::clone(&status_arc);
                let lg_vm = logger.clone();
                match SdkEmulatorProcess::spawn(&emu_bin, &avd_spec, move |line| {
                    log_line(&st_log, lg_vm.as_deref(), &line);
                }) {
                    Ok(emu) => {
                        let emu_serial = emu.serial();
                        if let Ok(mut slot) = sdk_emu_arc.lock() {
                            *slot = Some(emu);
                        }
                        let wait_msg = if is_snapshot {
                            format!("[WAIT] QUICK BOOTING {emu_serial} FROM SNAPSHOT...")
                        } else {
                            format!("[WAIT] COLD BOOTING {emu_serial} (first boot may take 2-4 min)...")
                        };
                        push_phase_log(&status_arc, logger.as_deref(), &wait_msg);
                        let status_diag = Arc::clone(&status_arc);
                        let logger_diag = logger.clone();
                        match droidlite_adb::wait_for_boot_completed_with_diagnostics(
                            &adb,
                            &emu_serial,
                            std::time::Duration::from_secs(boot_timeout_secs),
                            poll_interval,
                            diag_interval,
                            || {
                                if let Ok(mut slot) = sdk_emu_arc.lock() {
                                    if let Some(emu) = slot.as_mut() {
                                        if let Some(code) = emu.try_exit_code() {
                                            return Err(format!(
                                                "SDK emulator exited early with code {code}"
                                            ));
                                        }
                                    }
                                }
                                Ok(())
                            },
                            |diag_line| {
                                push_phase_log(&status_diag, logger_diag.as_deref(), &diag_line);
                            },
                        ) {
                            Ok(()) => {
                                push_phase_log(
                                    &status_arc,
                                    logger.as_deref(),
                                    "[WAIT] SETTLING SYSTEM UI...",
                                );
                                let _ = droidlite_adb::wait_for_system_ui_ready(
                                    &adb,
                                    &emu_serial,
                                    std::time::Duration::from_secs(20),
                                    std::time::Duration::from_millis(500),
                                );
                                let _ = droidlite_adb::apply_flutter_performance_tuning(
                                    &adb,
                                    &emu_serial,
                                );
                                if !is_snapshot {
                                    push_phase_log(
                                        &status_arc,
                                        logger.as_deref(),
                                        "[WAIT] SAVING QUICK BOOT SNAPSHOT...",
                                    );
                                    match adb.emu_command(
                                        &emu_serial,
                                        &["avd", "snapshot", "save", SDK_READY_SNAPSHOT_NAME],
                                    ) {
                                        Ok(out) => {
                                            match write_sdk_snapshot_fingerprint(
                                                &avd_dir,
                                                SDK_READY_SNAPSHOT_NAME,
                                                &fingerprint,
                                            ) {
                                                Ok(()) => {
                                                    log_line(
                                                        &status_arc,
                                                        logger.as_deref(),
                                                        "[OK] QUICK BOOT SNAPSHOT SAVED (next launch ~15s)",
                                                    );
                                                }
                                                Err(err) => {
                                                    let detail = out.trim();
                                                    let msg = if detail.is_empty() {
                                                        format!("[WARN] QUICK BOOT SNAPSHOT SKIPPED: {err}")
                                                    } else {
                                                        format!("[WARN] QUICK BOOT SNAPSHOT SKIPPED: {err} ({detail})")
                                                    };
                                                    log_line(&status_arc, logger.as_deref(), &msg);
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            log_line(
                                                &status_arc,
                                                logger.as_deref(),
                                                &format!("[WARN] QUICK BOOT SNAPSHOT SKIPPED: {err}"),
                                            );
                                        }
                                    }
                                }
                                connected_serial = Some(emu_serial);
                                break;
                            }
                            Err(e) => {
                                if is_snapshot && has_fallback {
                                    if let Ok(mut slot) = sdk_emu_arc.lock() {
                                        if let Some(mut old) = slot.take() {
                                            old.stop_gracefully(Some(&adb_bin));
                                        }
                                    }
                                    invalidate_sdk_snapshot(&avd_dir, SDK_READY_SNAPSHOT_NAME);
                                    log_line(
                                        &status_arc,
                                        logger.as_deref(),
                                        &format!(
                                            "[WARN] SNAPSHOT BOOT FAILED ({e}) - RETRYING CLEAN COLD BOOT..."
                                        ),
                                    );
                                    continue;
                                }
                                let exit_code = sdk_emu_arc.lock().ok().and_then(|mut s| {
                                    s.as_mut().and_then(|emu| emu.try_exit_code())
                                });
                                let diag =
                                    droidlite_adb::collect_boot_diagnostics(&adb, &emu_serial);
                                let summary = format!(
                                    "[DIAG] ADB={} BOOT={} ANIM={} SF={}",
                                    diag.device_state,
                                    diag.sys_boot_completed,
                                    diag.bootanim,
                                    diag.surfaceflinger
                                );
                                let top_errs = diag.highlight_error_lines(3);
                                let is_timeout =
                                    matches!(e, droidlite_adb::AdbError::BootTimeout { .. });
                                let next_step = format_sdk_boot_failure_hint(is_timeout);
                                let tag = if is_timeout {
                                    "BOOT TIMEOUT"
                                } else {
                                    "EMULATOR EXITED"
                                };
                                if let Some(code) = exit_code {
                                    log_line(
                                        &status_arc,
                                        logger.as_deref(),
                                        &format!("[DIAG] EMULATOR_EXIT_CODE={code}"),
                                    );
                                }
                                log_line(&status_arc, logger.as_deref(), &summary);
                                for err_line in &top_errs {
                                    log_line(
                                        &status_arc,
                                        logger.as_deref(),
                                        &format!("[DIAG] {err_line}"),
                                    );
                                }
                                log_line(
                                    &status_arc,
                                    logger.as_deref(),
                                    &format!("[ERR] {tag}: {e}"),
                                );
                                if let Some(ref l) = logger {
                                    let mut full_report = diag.format_full_report();
                                    if let Some(code) = exit_code {
                                        full_report =
                                            format!("emulator_exit_code={code}\n{full_report}");
                                    }
                                    if l.write_artifact("boot-diagnostics.log", &full_report)
                                        .is_ok()
                                    {
                                        log_line(
                                            &status_arc,
                                            None,
                                            &format!("[LOG] SAVED: {}", l.session_dir().display()),
                                        );
                                    }
                                }
                                log_line(
                                    &status_arc,
                                    logger.as_deref(),
                                    &format!("[NEXT] {next_step}"),
                                );
                                if let Ok(mut st) = status_arc.lock() {
                                    st.setup_phase = SetupPhase::ActionRequired {
                                        next_step: next_step.to_string(),
                                    };
                                }
                                if let Ok(mut slot) = sdk_emu_arc.lock() {
                                    if let Some(mut old) = slot.take() {
                                        old.stop_gracefully(Some(&adb_bin));
                                    }
                                }
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        if is_snapshot && has_fallback {
                            invalidate_sdk_snapshot(&avd_dir, SDK_READY_SNAPSHOT_NAME);
                            log_line(
                                &status_arc,
                                logger.as_deref(),
                                &format!(
                                    "[WARN] SNAPSHOT LAUNCH FAILED ({e}) - RETRYING CLEAN COLD BOOT..."
                                ),
                            );
                            continue;
                        }
                        let next_step = format_sdk_boot_failure_hint(false);
                        log_line(
                            &status_arc,
                            logger.as_deref(),
                            &format!("[ERR] EMULATOR START FAILED: {e}"),
                        );
                        log_line(
                            &status_arc,
                            logger.as_deref(),
                            &format!("[NEXT] {next_step}"),
                        );
                        if let Ok(mut st) = status_arc.lock() {
                            st.setup_phase = SetupPhase::ActionRequired {
                                next_step: next_step.to_string(),
                            };
                        }
                        return;
                    }
                }
            }
        } else if upstream_qemu.is_some() {
            // Auto-fit guest RAM on laptops with tight free physical memory for non-SDK QEMU.
            if free_ram < cfg.ram_mb as u64 + 512 && cfg.ram_mb > 1024 {
                cfg.ram_mb = 1024;
                push_phase_log(
                    &status_arc,
                    logger.as_deref(),
                    "[INFO] AUTO-FIT RAM TO 1024 MB",
                );
            }
            if let Ok(mut st) = status_arc.lock() {
                st.setup_phase = SetupPhase::Running {
                    step: 5,
                    total: 5,
                    progress_pct: None,
                    current_action: format!("Booting Android VM ({} MB RAM)...", cfg.ram_mb),
                    download_target: None,
                };
                st.vm_state_label = format!("Booting Android ({} MB RAM)...", cfg.ram_mb);
                st.push_log(format!("[RUN] BOOTING ANDROID VM ({} MB RAM)...", cfg.ram_mb));
            }
            if let Some(ref l) = logger {
                l.log(&format!("[RUN] BOOTING ANDROID VM ({} MB RAM)...", cfg.ram_mb));
            }
            let mut instance = make_real_app_for(&paths);
            match instance.start(&paths, &cfg, false, false, false) {
                Ok(()) => {
                    push_phase_log(&status_arc, logger.as_deref(), "[OK] ANDROID VM BOOTED");
                    let _ = instance.prepare_flutter_session(&cfg, &[]);
                    connected_serial = Some(serial.clone());
                    if let Ok(mut slot) = app_arc.lock() {
                        *slot = Some(instance);
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = status_arc.lock() {
                        st.push_log(format!("[ERR] BOOT FAILED: {e}"));
                        st.push_log("[NEXT] CHECK RAM / WHPX & RETRY");
                        st.vm_state_label = format!("Boot err: {e}");
                        st.setup_phase = SetupPhase::ActionRequired {
                            next_step: "Check RAM / WHPX & retry".to_string(),
                        };
                    }
                    return;
                }
            }
        } else {
            if let Ok(mut st) = status_arc.lock() {
                let msg = "Install upstream QEMU or SDK Emulator";
                st.push_log("[ERR] NO COMPATIBLE VM ENGINE");
                st.push_log(format!("[NEXT] {msg}"));
                st.setup_phase = SetupPhase::ActionRequired {
                    next_step: msg.to_string(),
                };
            }
            return;
        }
    }

    if let Some(live_serial) = connected_serial {
        if let Ok(mut s) = active_serial_arc.lock() {
            *s = Some(live_serial.clone());
        }
        if let Ok(mut st) = status_arc.lock() {
            st.vm_running = true;
            st.adb_ready = true;
            st.adb_label = format!("{live_serial}  connected");
            st.flutter_label = "ready in flutter devices".to_string();
            st.vm_state_label = "Android VM live".to_string();
            st.setup_hint = format!("flutter run -d {live_serial} --no-enable-impeller");
            st.setup_phase = SetupPhase::CompletedReady;
        }
        log_line(
            &status_arc,
            logger.as_deref(),
            &format!("[DONE] CONNECTED: {live_serial}"),
        );
        log_line(
            &status_arc,
            logger.as_deref(),
            "[STREAM] ATTACHING LIVE DISPLAY...",
        );

        // Launch scrcpy-server v2.7 (deadlock-free control handshake) FIRST, wait briefly
        // for it to bind `localabstract:scrcpy`, and only then attach ScrcpyStreamHandle.
        let mut scrcpy_started = false;
        let scrcpy_jar_opt = find_scrcpy_server_jar(&paths.data_root);
        if let Some(jar_path) = scrcpy_jar_opt.clone() {
            let display_cfg =
                DisplayConfig::for_flutter_smooth(live_serial.clone(), cfg.stream_port, jar_path);
            match start_scrcpy_session(&adb, &display_cfg) {
                Ok(session) => {
                    let log_arc = Arc::clone(&status_arc);
                    let lg_sc = logger.clone();
                    match ScrcpyServerProcess::spawn_with_logs(
                        &adb_bin,
                        &live_serial,
                        &session.launch_args,
                        move |line| {
                            log_line(&log_arc, lg_sc.as_deref(), &line);
                        },
                    ) {
                        Ok(proc_h) => {
                            if let Ok(mut slot) = scrcpy_arc.lock() {
                                *slot = Some(proc_h);
                            }
                            scrcpy_started = true;
                            log_line(
                                &status_arc,
                                logger.as_deref(),
                                "[OK] SCRCPY-SERVER STARTED",
                            );
                        }
                        Err(e) => {
                            log_line(
                                &status_arc,
                                logger.as_deref(),
                                &format!("[WARN] SCRCPY LAUNCH: {e}"),
                            );
                        }
                    }
                }
                Err(e) => {
                    log_line(
                        &status_arc,
                        logger.as_deref(),
                        &format!("[WARN] SCRCPY SETUP: {e}"),
                    );
                }
            }
        } else {
            log_line(
                &status_arc,
                logger.as_deref(),
                "[WARN] SCRCPY JAR MISSING - USING FALLBACK",
            );
        }

        if scrcpy_started {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }

        let stream_log_arc = Arc::clone(&status_arc);
        let lg_st = logger.clone();
        let stream_handle = Arc::new(ScrcpyStreamHandle::connect_with_logs(
            cfg.stream_port,
            Box::new(|w, h| build_default_decoder_chain(w, h)),
            move |line| {
                log_line(&stream_log_arc, lg_st.as_deref(), &line);
            },
        ));
        if let Ok(mut slot) = stream_slot_arc.lock() {
            *slot = Some(Arc::clone(&stream_handle));
        }

        // Auto-recovery supervisor: restarts scrcpy-server and re-applies `adb forward`
        // if the guest process exits or the host adb forward drops mid-session.
        if let Some(rec_jar) = scrcpy_jar_opt {
            let adb_rec_bin = adb_bin.clone();
            let serial_rec = live_serial.clone();
            let stream_rec = Arc::clone(&stream_handle);
            let scrcpy_rec = Arc::clone(&scrcpy_arc);
            let status_rec = Arc::clone(&status_arc);
            let logger_rec = logger.clone();
            let stream_port_rec = cfg.stream_port;
            std::thread::spawn(move || {
                let init_deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                while stream_rec.is_running() && std::time::Instant::now() < init_deadline {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                let adb_rec = AdbClient::new(adb_rec_bin.clone(), OsCommandRunner);
                let rec_cfg = DisplayConfig::for_flutter_smooth(
                    serial_rec.clone(),
                    stream_port_rec,
                    rec_jar,
                );
                while stream_rec.is_running() {
                    let h264_live = stream_rec.is_h264_live();
                    let server_running = scrcpy_rec
                        .lock()
                        .ok()
                        .and_then(|mut g| g.as_mut().map(|p| p.is_running()))
                        .unwrap_or(false);
                    let reconnect_attempt = match stream_rec.state() {
                        droidlite_display::StreamState::Reconnecting { attempt, .. } => {
                            Some(attempt)
                        }
                        _ => None,
                    };
                    if should_recover_scrcpy_server(h264_live, server_running, reconnect_attempt) {
                        if adb_rec.device_state(&serial_rec).ok() != Some(AdbDeviceState::Device) {
                            std::thread::sleep(std::time::Duration::from_secs(3));
                            continue;
                        }
                        if let Ok(session) = start_scrcpy_session(&adb_rec, &rec_cfg) {
                            if let Ok(mut slot) = scrcpy_rec.lock() {
                                if let Some(mut old) = slot.take() {
                                    old.stop();
                                }
                            }
                            let log_arc = Arc::clone(&status_rec);
                            let lg_sc = logger_rec.clone();
                            if let Ok(proc_h) = ScrcpyServerProcess::spawn_with_logs(
                                &adb_rec_bin,
                                &serial_rec,
                                &session.launch_args,
                                move |line| {
                                    log_line(&log_arc, lg_sc.as_deref(), &line);
                                },
                            ) {
                                if let Ok(mut slot) = scrcpy_rec.lock() {
                                    *slot = Some(proc_h);
                                }
                                log_line(
                                    &status_rec,
                                    logger_rec.as_deref(),
                                    "[STREAM] AUTO-RECOVERED SCRCPY-SERVER",
                                );
                            }
                        }
                        let cool_deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(6);
                        while stream_rec.is_running() && std::time::Instant::now() < cool_deadline {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                        continue;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            });
        }

        // Gentle ADB screencap fallback: waits 20s for real H.264, yields immediately once H.264
        // is live, and throttles to 500ms so SurfaceFlinger never starves into an ANR dialog.
        let adb_cap = adb_bin.clone();
        let serial_cap = live_serial.clone();
        let stream_cap = Arc::clone(&stream_handle);
        let status_cap = Arc::clone(&status_arc);
        let logger_cap = logger.clone();
        std::thread::spawn(move || {
            let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while std::time::Instant::now() < wait_deadline {
                if !stream_cap.is_running() || stream_cap.is_h264_live() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            let mut logged_on = false;
            while stream_cap.is_running() {
                if stream_cap.is_h264_live() {
                    logged_on = false;
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }
                if !logged_on {
                    log_line(
                        &status_cap,
                        logger_cap.as_deref(),
                        "[STREAM] LIVE ADB SCREENCAP FALLBACK ON",
                    );
                    logged_on = true;
                }
                let mut cmd = std::process::Command::new(&adb_cap);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x08000000);
                }
                cmd.args(["-s", &serial_cap, "exec-out", "screencap"]);
                if let Ok(out) = cmd.output() {
                    if out.status.success() {
                        if let Some(frame) = parse_raw_screencap(&out.stdout) {
                            stream_cap.push_external_frame(frame, "adb-live");
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
    }
}

pub fn build_flutter_run_stream_config(
    serial: &str,
    stream_port: u16,
    server_jar: PathBuf,
) -> DisplayConfig {
    DisplayConfig::for_flutter_smooth(serial.to_string(), stream_port, server_jar)
}

pub fn should_recover_scrcpy_server(
    h264_live: bool,
    server_running: bool,
    reconnect_attempt: Option<u32>,
) -> bool {
    !h264_live && (!server_running || reconnect_attempt.is_some_and(|a| a >= 4))
}

pub fn format_sdk_boot_failure_hint(is_timeout: bool) -> &'static str {
    if is_timeout {
        "Check log or set DROIDLITE_BOOT_TIMEOUT_SECS / DROIDLITE_SDK_GPU=swiftshader_indirect"
    } else {
        "Check SDK emulator or try DROIDLITE_SDK_GPU=swiftshader_indirect"
    }
}

fn start_live_stream_with_config(
    display_cfg: &DisplayConfig,
) -> (Option<ScrcpyServerProcess>, Option<Arc<ScrcpyStreamHandle>>) {
    let Ok(adb_bin) = find_adb_binary(None) else {
        return (None, None);
    };

    let adb = AdbClient::new(adb_bin.clone(), OsCommandRunner);
    let session = match start_scrcpy_session(&adb, display_cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("WARN: scrcpy session setup failed: {e}");
            return (None, None);
        }
    };
    let server_proc =
        match ScrcpyServerProcess::spawn(&adb_bin, &display_cfg.serial, &session.launch_args) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("WARN: scrcpy server launch failed: {e}");
                return (None, None);
            }
        };
    std::thread::sleep(std::time::Duration::from_millis(350));
    let handle = Arc::new(ScrcpyStreamHandle::connect(
        session.local_port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    ));
    (Some(server_proc), Some(handle))
}
