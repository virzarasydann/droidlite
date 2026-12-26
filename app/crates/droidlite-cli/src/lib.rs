pub mod orchestrator;
pub mod setup;

pub use orchestrator::{DoctorCheck, DroidLiteApp};
pub use setup::{
    discover_sdk_roots, find_base_image, find_base_image_in, find_qemu_binary_in, run_auto_setup,
    SetupSummary,
};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand};
use droidlite_adb::{
    build_flutter_run_args, find_adb_binary, find_flutter_binary, AdbClient, AdbDeviceState,
    OsCommandRunner,
};
use droidlite_core::{
    check_for_update, cleanup_old_binary_backup, download_and_apply_update, AppPaths, DisplaySpec,
    HostProbe, ImageManifest, InstanceConfig, OsCurlHttpClient, SystemHostProbe, TargetOs,
    UpdateCheckResult, UpdateConfig, UpdateInfo,
};
use droidlite_display::{
    build_default_decoder_chain, find_ffmpeg_binary, find_scrcpy_server_jar,
    run_viewer_with_options, start_scrcpy_session, DecoderChain, DisplayConfig,
    ScrcpyServerProcess, ScrcpyStreamHandle, SoftwareFallbackDecoder, UpdateNotification,
    ViewerEvent, ViewerOptions, ViewerStatusInfo,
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
    let qemu_ready = find_qemu_binary(&paths.data_root).is_some();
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
            "Enable WHPX (Win) or KVM (Linux)".to_string(),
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
            let mut active_stream: Option<Arc<ScrcpyStreamHandle>> = None;
            let _scrcpy_proc_holder: Arc<Mutex<Option<ScrcpyServerProcess>>> =
                Arc::new(Mutex::new(None));

            if interactive {
                // 1) Background GitHub Releases update checker (online notification reminder).
                let upd_cfg = UpdateConfig::load_or_default(&paths.data_root.join("update.toml"));
                if upd_cfg.check_on_startup {
                    let note_bg = Arc::clone(&update_notification);
                    let info_bg = Arc::clone(&pending_update);
                    let repo = upd_cfg.repo.clone();
                    std::thread::spawn(move || {
                        if let Ok(UpdateCheckResult::UpdateAvailable(info)) = check_for_update(
                            &OsCurlHttpClient,
                            &repo,
                            env!("CARGO_PKG_VERSION"),
                            TargetOs::current(),
                        ) {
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
                    });
                }

                // 2) Auto-connect shared Android SDK ADB server (and auto-boot VM if ready) so
                // `flutter devices` detects 127.0.0.1:<port> automatically on Windows & Linux.
                let paths_bg = paths.clone();
                let cfg_bg = cfg.clone();
                let status_bg = Arc::clone(&live_status);
                let app_bg = Arc::clone(&auto_app);
                let scrcpy_bg = Arc::clone(&_scrcpy_proc_holder);
                let has_stream_jar = find_scrcpy_server_jar(&paths.data_root).is_some();
                if has_stream_jar {
                    active_stream = Some(Arc::new(ScrcpyStreamHandle::connect(
                        cfg.stream_port,
                        Box::new(|w, h| build_default_decoder_chain(w, h)),
                    )));
                }
                std::thread::spawn(move || {
                    try_connect_or_boot_vm(paths_bg, cfg_bg, status_bg, app_bg, scrcpy_bg, false);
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
            let scrcpy_setup = Arc::clone(&_scrcpy_proc_holder);
            let viewer_res = run_viewer_with_options(
                display_cfg,
                decoder,
                opts,
                Box::new(move |ev: ViewerEvent| match ev {
                    ViewerEvent::DropApk(ref path) => {
                        if let Ok(adb_bin) = find_adb_binary(None) {
                            let client = AdbClient::new(adb_bin, OsCommandRunner);
                            let _ = client.install_apk(&serial_drop, Path::new(path));
                        }
                    }
                    ViewerEvent::RunSetupOrStart => {
                        let p = paths_setup.clone();
                        let c = cfg_setup.clone();
                        let st = Arc::clone(&status_setup);
                        let ap = Arc::clone(&app_setup);
                        let sc = Arc::clone(&scrcpy_setup);
                        std::thread::spawn(move || {
                            try_connect_or_boot_vm(p, c, st, ap, sc, true);
                        });
                    }
                    ViewerEvent::InstallUpdate => {
                        let maybe_info = info_on_click.lock().ok().and_then(|g| g.clone());
                        if let Some(info) = maybe_info {
                            let note_done = Arc::clone(&note_on_click);
                            let upd_dir = updates_dir.clone();
                            std::thread::spawn(move || {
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
            let app = Arc::new(Mutex::new(make_real_app()));
            {
                let mut guard = app.lock().unwrap();
                let _ = guard.cleanup_stale_adb(cfg.adb_port);
                if let Err(e) = guard.start(&paths, &cfg, quick_boot, cold, allow_slow_tcg) {
                    eprintln!("error: {e}");
                    return 1;
                }
                if let Err(e) = guard.prepare_flutter_session(&cfg, &reverse) {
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
            println!("Ready! Run: flutter run -d {serial}");

            let (_scrcpy_proc, stream_handle) =
                start_live_stream(&paths, &cfg, &serial, fps, bitrate, scrcpy_jar.as_deref());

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

            let app = Arc::new(Mutex::new(make_real_app()));
            let mut started_vm = false;
            if !adb_ready {
                let mut guard = app.lock().unwrap();
                let _ = guard.cleanup_stale_adb(cfg.adb_port);
                if let Err(e) = guard.start(&paths, &cfg, false, false, allow_slow_tcg) {
                    eprintln!("error: {e}");
                    return 1;
                }
                if let Err(e) = guard.prepare_flutter_session(&cfg, &reverse) {
                    eprintln!("WARN: flutter tuning step incomplete: {e}");
                }
                started_vm = true;
            }

            let (_scrcpy_proc, stream_handle) =
                start_live_stream(&paths, &cfg, &serial, 60, 6_000_000, scrcpy_jar.as_deref());

            // Spawn `flutter run -d <serial>` with inherited stdio for Hot Reload (r/R).
            let run_args = build_flutter_run_args(&serial, &flutter_args);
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
            let display_cfg = DisplayConfig::for_flutter_smooth(
                serial.clone(),
                cfg.stream_port,
                scrcpy_jar.unwrap_or_else(|| PathBuf::from("scrcpy-server.jar")),
            );
            let opts = ViewerOptions {
                screenshot_path: cli.screenshot,
                screenshot_frames: 120,
                status,
                stream: stream_handle,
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
            let cfg_path = paths.data_root.join("update.toml");
            let mut upd_cfg = UpdateConfig::load_or_default(&cfg_path);
            if let Some(r) = repo {
                upd_cfg.repo = r;
                let _ = upd_cfg.save(&cfg_path);
            }
            match check_for_update(
                &OsCurlHttpClient,
                &upd_cfg.repo,
                env!("CARGO_PKG_VERSION"),
                TargetOs::current(),
            ) {
                Ok(UpdateCheckResult::UpToDate { current_version }) => {
                    println!("DroidLite v{current_version} is already up to date ({}).", upd_cfg.repo);
                    0
                }
                Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                    println!(
                        "Update available: v{} -> v{} ({})",
                        info.current_version, info.latest_version, info.asset_name
                    );
                    if check {
                        println!("Run `droidlite update` to download and install automatically.");
                        return 0;
                    }
                    let exe = match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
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
                            println!(
                                "Updated {} to v{}. Restart DroidLite to use the new version.",
                                path.display(),
                                info.latest_version
                            );
                            0
                        }
                        Err(e) => {
                            eprintln!("error: update failed: {e}");
                            1
                        }
                    }
                }
                Err(e) => {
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
    }
}

fn try_connect_or_boot_vm(
    paths: AppPaths,
    mut cfg: InstanceConfig,
    status_arc: Arc<Mutex<ViewerStatusInfo>>,
    app_arc: Arc<Mutex<Option<DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe>>>>,
    scrcpy_arc: Arc<Mutex<Option<ScrcpyServerProcess>>>,
    run_setup_first: bool,
) {
    if run_setup_first {
        if let Ok(mut st) = status_arc.lock() {
            st.vm_state_label = "Running auto-setup...".to_string();
        }
        let status_prog = Arc::clone(&status_arc);
        let res = run_auto_setup(&paths, &mut |msg| {
            if let Ok(mut st) = status_prog.lock() {
                st.vm_state_label = msg.to_string();
            }
        });
        let probe = SystemHostProbe;
        let refreshed = build_status_info(&paths, &cfg, &probe);
        if let Ok(mut st) = status_arc.lock() {
            *st = refreshed;
            if let Ok(ref sum) = res {
                if let Some(last) = sum.notes.last() {
                    st.setup_hint = last.clone();
                }
            } else if let Err(ref e) = res {
                st.vm_state_label = e.clone();
            }
        }
    }

    let Ok(adb_bin) = find_adb_binary(None) else {
        if let Ok(mut st) = status_arc.lock() {
            st.vm_state_label = "ADB not found (install Android SDK)".to_string();
        }
        return;
    };

    let serial = format!("127.0.0.1:{}", cfg.adb_port);
    let adb = AdbClient::new(adb_bin.clone(), OsCommandRunner);
    let _ = adb.start_server();
    let _ = droidlite_adb::cleanup_stale_adb_endpoints(&adb, cfg.adb_port);

    let mut connected_serial = adb
        .list_devices()
        .ok()
        .and_then(|devs| {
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
        let has_qemu = find_qemu_binary(&paths.data_root).is_some();
        let has_img = find_base_image(&paths).is_some();
        let has_accel = match probe.target_os() {
            TargetOs::Linux => probe.has_kvm(),
            TargetOs::Windows => probe.has_whpx(),
        };
        if !has_qemu || !has_img || !has_accel {
            if let Ok(mut st) = status_arc.lock() {
                st.qemu_ready = has_qemu;
                st.image_ready = has_img;
                st.accel_ready = has_accel;
                st.vm_state_label = match (has_accel, has_qemu, has_img) {
                    (false, _, _) => "Enable WHPX/KVM first".to_string(),
                    (_, false, false) => "Need QEMU + Android image".to_string(),
                    (_, false, true) => "Need QEMU binary".to_string(),
                    (_, true, false) => "Need Android 13 image".to_string(),
                    _ => "VM stopped".to_string(),
                };
            }
            return;
        }

        // Auto-fit guest RAM on 8 GB laptops with ~1.4-2.0 GB free physical memory.
        let free_ram = probe.free_ram_mb();
        if free_ram < cfg.ram_mb as u64 + 512 && free_ram >= 1536 {
            cfg.ram_mb = 1024;
        }

        if let Ok(mut st) = status_arc.lock() {
            st.vm_state_label = format!("Booting Android ({} MB RAM)...", cfg.ram_mb);
        }
        let mut instance = make_real_app_for(&paths);
        match instance.start(&paths, &cfg, false, false, false) {
            Ok(()) => {
                let _ = instance.prepare_flutter_session(&cfg, &[]);
                connected_serial = Some(serial.clone());
                if let Ok(mut slot) = app_arc.lock() {
                    *slot = Some(instance);
                }
            }
            Err(e) => {
                if let Ok(mut st) = status_arc.lock() {
                    st.vm_state_label = format!("Boot err: {e}");
                }
                return;
            }
        }
    }

    if let Some(live_serial) = connected_serial {
        if let Ok(mut st) = status_arc.lock() {
            st.vm_running = true;
            st.adb_ready = true;
            st.adb_label = format!("{live_serial}  connected");
            st.flutter_label = "ready in flutter devices".to_string();
            st.vm_state_label = "Android VM live".to_string();
            st.setup_hint = format!("flutter run -d {live_serial}");
        }
        if let Some(jar_path) = find_scrcpy_server_jar(&paths.data_root) {
            let display_cfg =
                DisplayConfig::for_flutter_smooth(live_serial.clone(), cfg.stream_port, jar_path);
            if let Ok(session) = start_scrcpy_session(&adb, &display_cfg) {
                if let Ok(proc_h) =
                    ScrcpyServerProcess::spawn(&adb_bin, &live_serial, &session.launch_args)
                {
                    if let Ok(mut slot) = scrcpy_arc.lock() {
                        *slot = Some(proc_h);
                    }
                }
            }
        }
    }
}

fn start_live_stream(
    paths: &AppPaths,
    cfg: &InstanceConfig,
    serial: &str,
    fps: u32,
    bitrate: u32,
    override_jar: Option<&Path>,
) -> (Option<ScrcpyServerProcess>, Option<Arc<ScrcpyStreamHandle>>) {
    let jar = override_jar
        .map(Path::to_path_buf)
        .or_else(|| find_scrcpy_server_jar(&paths.data_root));
    let (Some(jar_path), Ok(adb_bin)) = (jar, find_adb_binary(None)) else {
        return (None, None);
    };

    let adb = AdbClient::new(adb_bin.clone(), OsCommandRunner);
    let display_cfg = DisplayConfig {
        serial: serial.to_string(),
        stream_port: cfg.stream_port,
        max_size: cfg.display.width.max(cfg.display.height).max(1280),
        bit_rate: bitrate,
        max_fps: fps,
        server_jar: jar_path,
    };

    let session = match start_scrcpy_session(&adb, &display_cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("WARN: scrcpy session setup failed: {e}");
            return (None, None);
        }
    };
    let server_proc = match ScrcpyServerProcess::spawn(&adb_bin, serial, &session.launch_args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("WARN: scrcpy server launch failed: {e}");
            return (None, None);
        }
    };
    let handle = Arc::new(ScrcpyStreamHandle::connect(
        session.local_port,
        Box::new(|w, h| build_default_decoder_chain(w, h)),
    ));
    (Some(server_proc), Some(handle))
}
