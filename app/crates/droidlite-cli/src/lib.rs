pub mod orchestrator;

pub use orchestrator::{DoctorCheck, DroidLiteApp};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand};
use droidlite_adb::{
    build_flutter_run_args, find_adb_binary, find_flutter_binary, AdbClient, AdbDeviceState,
    OsCommandRunner,
};
use droidlite_core::{
    AppPaths, DisplaySpec, HostProbe, ImageManifest, InstanceConfig, SystemHostProbe, TargetOs,
};
use droidlite_display::{
    build_default_decoder_chain, find_ffmpeg_binary, find_scrcpy_server_jar,
    run_viewer_with_options, start_scrcpy_session, DecoderChain, DisplayConfig,
    ScrcpyServerProcess, ScrcpyStreamHandle, SoftwareFallbackDecoder, ViewerEvent, ViewerOptions,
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
    let qemu_name = if cfg!(target_os = "windows") {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };
    let qemu_ready = which_in_path(qemu_name).is_some();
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

    ViewerStatusInfo {
        accel_ready,
        qemu_ready,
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
            if adb_ready { "adb ok" } else { "adb missing" }
        ),
        flutter_label: if flutter_ready {
            "flutter CLI detected".to_string()
        } else {
            "flutter CLI not installed".to_string()
        },
        stream_label,
    }
}

fn make_real_app() -> DroidLiteApp<QemuHeadlessBackend, OsCommandRunner, SystemHostProbe> {
    let adb_bin = find_adb_binary(None).unwrap_or_else(|_| {
        PathBuf::from(if cfg!(target_os = "windows") { "adb.exe" } else { "adb" })
    });
    let flutter_name = if cfg!(target_os = "windows") {
        "flutter.bat"
    } else {
        "flutter"
    };
    DroidLiteApp::new(
        QemuHeadlessBackend::new(),
        AdbClient::new(adb_bin, OsCommandRunner),
        SystemHostProbe,
    )
    .with_flutter_bin(which_in_path(flutter_name))
}

pub fn run_from_env() -> i32 {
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
                stream: None,
            };
            if let Err(e) = run_viewer_with_options(
                display_cfg,
                decoder,
                opts,
                Box::new(|_ev: ViewerEvent| {}),
            ) {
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
