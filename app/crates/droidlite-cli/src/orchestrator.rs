use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use droidlite_adb::{
    apply_flutter_performance_tuning, apply_runtime_tuning, cleanup_stale_adb_endpoints,
    find_adb_binary, setup_flutter_port_reverses, wait_for_boot_completed,
    wait_for_flutter_device, AdbClient, AdbDeviceState, CommandRunner, RuntimeTuningOptions,
};
use droidlite_core::{
    acquire_lock, cleanup_stale_lock, create_qcow2_overlay, evaluate_snapshot_compatibility,
    release_lock, reset_overlay, run_preflight, verify_sha256, AppPaths, GpuMode, HostProbe,
    ImageManifest, InstanceConfig, InstanceLock, OsOverlayRunner, OverlayRunner, PidChecker,
    SnapshotDecision, SnapshotMeta, SystemPidChecker, TargetOs,
};
use droidlite_display::{find_ffmpeg_binary, find_scrcpy_server_jar};
use droidlite_vmm::{QmpEndpoint, VmBackend, VmStartSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub struct DroidLiteApp<
    B: VmBackend,
    R: CommandRunner,
    P: HostProbe,
    O: OverlayRunner = OsOverlayRunner,
    C: PidChecker = SystemPidChecker,
> {
    backend: B,
    adb: AdbClient<R>,
    probe: P,
    overlay_runner: O,
    pid_checker: C,
    qemu_bin: PathBuf,
    base_image_override: Option<PathBuf>,
    flutter_bin: Option<PathBuf>,
    active_port: Option<u16>,
    boot_timeout: Duration,
    boot_poll: Duration,
}

impl<B: VmBackend, R: CommandRunner, P: HostProbe>
    DroidLiteApp<B, R, P, OsOverlayRunner, SystemPidChecker>
{
    pub fn new(backend: B, adb: AdbClient<R>, probe: P) -> Self {
        Self {
            backend,
            adb,
            probe,
            overlay_runner: OsOverlayRunner,
            pid_checker: SystemPidChecker,
            qemu_bin: PathBuf::from(if cfg!(target_os = "windows") {
                "qemu-system-x86_64.exe"
            } else {
                "qemu-system-x86_64"
            }),
            base_image_override: None,
            flutter_bin: None,
            active_port: None,
            boot_timeout: Duration::from_secs(60),
            boot_poll: Duration::from_millis(500),
        }
    }
}

impl<B: VmBackend, R: CommandRunner, P: HostProbe, O: OverlayRunner, C: PidChecker>
    DroidLiteApp<B, R, P, O, C>
{
    pub fn with_overlay_runner<O2: OverlayRunner>(
        self,
        overlay_runner: O2,
    ) -> DroidLiteApp<B, R, P, O2, C> {
        DroidLiteApp {
            backend: self.backend,
            adb: self.adb,
            probe: self.probe,
            overlay_runner,
            pid_checker: self.pid_checker,
            qemu_bin: self.qemu_bin,
            base_image_override: self.base_image_override,
            flutter_bin: self.flutter_bin,
            active_port: self.active_port,
            boot_timeout: self.boot_timeout,
            boot_poll: self.boot_poll,
        }
    }

    pub fn with_pid_checker<C2: PidChecker>(
        self,
        pid_checker: C2,
    ) -> DroidLiteApp<B, R, P, O, C2> {
        DroidLiteApp {
            backend: self.backend,
            adb: self.adb,
            probe: self.probe,
            overlay_runner: self.overlay_runner,
            pid_checker,
            qemu_bin: self.qemu_bin,
            base_image_override: self.base_image_override,
            flutter_bin: self.flutter_bin,
            active_port: self.active_port,
            boot_timeout: self.boot_timeout,
            boot_poll: self.boot_poll,
        }
    }

    pub fn with_qemu_bin(mut self, qemu_bin: PathBuf) -> Self {
        self.qemu_bin = qemu_bin;
        self
    }

    pub fn with_base_image(mut self, base_image: PathBuf) -> Self {
        self.base_image_override = Some(base_image);
        self
    }

    pub fn with_flutter_bin(mut self, flutter_bin: Option<PathBuf>) -> Self {
        self.flutter_bin = flutter_bin;
        self
    }

    pub fn with_boot_timing(mut self, timeout: Duration, poll: Duration) -> Self {
        self.boot_timeout = timeout;
        self.boot_poll = poll;
        self
    }

    pub fn init(&self, paths: &AppPaths, manifest: &ImageManifest) -> Result<(), String> {
        fs::create_dir_all(&paths.base_dir)
            .map_err(|e| format!("Failed to create base dir {}: {e}", paths.base_dir.display()))?;
        fs::create_dir_all(&paths.instance_dir).map_err(|e| {
            format!(
                "Failed to create instance dir {}: {e}",
                paths.instance_dir.display()
            )
        })?;

        let mut primary_base: Option<PathBuf> = None;
        for entry in &manifest.files {
            let file_path = paths.base_dir.join(&entry.name);
            verify_sha256(&file_path, &entry.sha256)
                .map_err(|e| format!("Base image verification failed for {}: {e}", entry.name))?;
            if primary_base.is_none() {
                primary_base = Some(file_path);
            }
        }

        let cfg = InstanceConfig::default_for(
            paths
                .instance_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("default"),
        );
        cfg.save(&paths.config_path).map_err(|e| e.to_string())?;

        if let Some(base_img) = primary_base {
            create_qcow2_overlay(&self.overlay_runner, &base_img, &paths.overlay_path, 4)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn start(
        &mut self,
        paths: &AppPaths,
        cfg: &InstanceConfig,
        quick_boot: bool,
        cold: bool,
        allow_slow_tcg: bool,
    ) -> Result<(), String> {
        if quick_boot && cfg.gpu_mode == GpuMode::Hardware3d {
            return Err(
                "Quick Boot (--quick-boot) is not supported in hardware3d GPU mode. Set gpu_mode = \"software2d\" in config.toml or omit --quick-boot."
                    .to_string(),
            );
        }

        let report = run_preflight(&self.probe, cfg, &paths.instance_dir, allow_slow_tcg)
            .map_err(|e| e.to_string())?;
        for warn in &report.warnings {
            eprintln!("WARN: {warn}");
        }

        let lock = InstanceLock {
            host_pid: std::process::id(),
            qemu_pid: None,
            adb_port: cfg.adb_port,
            stream_port: cfg.stream_port,
        };
        acquire_lock(&paths.lock_path, &lock, &self.pid_checker).map_err(|e| e.to_string())?;

        let quick_boot_tag = if quick_boot && !cold {
            if paths.snapshot_meta_path.exists() {
                match SnapshotMeta::load(&paths.snapshot_meta_path) {
                    Ok(meta) => {
                        match evaluate_snapshot_compatibility(&meta, cfg, &meta.base_sha256) {
                            SnapshotDecision::UseSnapshot => Some(meta.tag),
                            SnapshotDecision::ColdBootAndInvalidate { reason } => {
                                eprintln!("WARN: Invalidating snapshot: {reason}");
                                let _ = fs::remove_file(&paths.snapshot_meta_path);
                                None
                            }
                        }
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&paths.snapshot_meta_path);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let qmp_endpoint = match self.probe.target_os() {
            TargetOs::Linux => QmpEndpoint::UnixSocket(paths.instance_dir.join("qmp.sock")),
            TargetOs::Windows => QmpEndpoint::TcpLoopback {
                port: cfg.stream_port.saturating_add(1),
            },
        };

        let base_image = self
            .base_image_override
            .clone()
            .unwrap_or_else(|| paths.base_dir.join("system.img"));

        let spec = VmStartSpec {
            qemu_bin: self.qemu_bin.clone(),
            target_os: self.probe.target_os(),
            accel: report.accel,
            config: cfg.clone(),
            base_image,
            overlay_path: paths.overlay_path.clone(),
            qmp_endpoint,
            quick_boot_tag,
        };

        if let Err(e) = self.backend.start(&spec) {
            let _ = release_lock(&paths.lock_path);
            return Err(e.to_string());
        }

        let serial = format!("127.0.0.1:{}", cfg.adb_port);
        let state = match self.adb.connect(cfg.adb_port) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.backend.stop();
                let _ = release_lock(&paths.lock_path);
                return Err(e.to_string());
            }
        };
        if state == AdbDeviceState::Unauthorized {
            let msg = state.user_message().to_string();
            let _ = self.adb.disconnect(cfg.adb_port);
            let _ = self.backend.stop();
            let _ = release_lock(&paths.lock_path);
            return Err(msg);
        }

        if let Err(e) = wait_for_boot_completed(&self.adb, &serial, self.boot_timeout, self.boot_poll)
        {
            let _ = self.adb.disconnect(cfg.adb_port);
            let _ = self.backend.stop();
            let _ = release_lock(&paths.lock_path);
            return Err(e.to_string());
        }

        if let Err(e) = apply_runtime_tuning(&self.adb, &serial, &RuntimeTuningOptions::default()) {
            let _ = self.adb.disconnect(cfg.adb_port);
            let _ = self.backend.stop();
            let _ = release_lock(&paths.lock_path);
            return Err(e.to_string());
        }

        self.active_port = Some(cfg.adb_port);
        Ok(())
    }

    pub fn install(&self, paths: &AppPaths, apk_path: &Path) -> Result<(), String> {
        let port = if let Some(p) = self.active_port {
            p
        } else if paths.config_path.exists() {
            InstanceConfig::load(&paths.config_path)
                .map_err(|e| e.to_string())?
                .adb_port
        } else {
            5555
        };
        let serial = format!("127.0.0.1:{port}");
        self.adb.install_apk(&serial, apk_path).map_err(|e| e.to_string())
    }

    pub fn stop(&mut self, paths: &AppPaths, save_snapshot_tag: Option<&str>) -> Result<(), String> {
        let port = self.active_port.take().unwrap_or_else(|| {
            InstanceConfig::load(&paths.config_path)
                .map(|c| c.adb_port)
                .unwrap_or(5555)
        });
        let _ = self.adb.disconnect(port);
        if let Some(tag) = save_snapshot_tag {
            self.backend.save_snapshot(tag).map_err(|e| e.to_string())?;
        }
        self.backend.stop().map_err(|e| e.to_string())?;
        release_lock(&paths.lock_path).map_err(|e| e.to_string())
    }

    pub fn reset(
        &mut self,
        paths: &AppPaths,
        cfg: &InstanceConfig,
        confirmed: bool,
    ) -> Result<(), String> {
        if !confirmed {
            return Err(
                "Reset aborted: confirmation required (pass --yes to wipe userdata.qcow2)"
                    .to_string(),
            );
        }
        self.stop(paths, None)?;
        let base_path = paths.base_dir.join("system.img");
        let _ = cfg;
        reset_overlay(
            &self.overlay_runner,
            &base_path,
            &paths.overlay_path,
            4,
            &paths.snapshot_meta_path,
        )
        .map_err(|e| e.to_string())
    }

    pub fn cleanup_stale_adb(&self, port: u16) -> Result<usize, String> {
        cleanup_stale_adb_endpoints(&self.adb, port).map_err(|e| e.to_string())
    }

    pub fn prepare_flutter_session(
        &self,
        cfg: &InstanceConfig,
        reverse_ports: &[u16],
    ) -> Result<(), String> {
        let serial = format!("127.0.0.1:{}", cfg.adb_port);
        apply_flutter_performance_tuning(&self.adb, &serial).map_err(|e| e.to_string())?;
        if !reverse_ports.is_empty() {
            setup_flutter_port_reverses(&self.adb, &serial, reverse_ports)
                .map_err(|e| e.to_string())?;
        }
        if let Some(ref fb) = self.flutter_bin {
            wait_for_flutter_device(&self.adb, fb, &serial, self.boot_timeout, self.boot_poll)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn doctor(&self, paths: &AppPaths, cfg: &InstanceConfig) -> Vec<DoctorCheck> {
        let mut checks = Vec::new();

        let (hv_ok, hv_detail) = match self.probe.target_os() {
            TargetOs::Linux => {
                if self.probe.has_kvm() {
                    (true, "/dev/kvm available".to_string())
                } else {
                    (
                        false,
                        "/dev/kvm unavailable (enable VT-x/AMD-V and kvm permissions)".to_string(),
                    )
                }
            }
            TargetOs::Windows => {
                if self.probe.has_whpx() {
                    (true, "WHPX available".to_string())
                } else {
                    (
                        false,
                        "WHPX unavailable (enable Windows Hypervisor Platform)".to_string(),
                    )
                }
            }
        };
        checks.push(DoctorCheck {
            name: "hypervisor".to_string(),
            ok: hv_ok,
            detail: hv_detail,
        });

        let free_ram = self.probe.free_ram_mb();
        let need_ram = cfg.ram_mb as u64 + 512;
        checks.push(DoctorCheck {
            name: "ram".to_string(),
            ok: free_ram >= need_ram,
            detail: format!("{free_ram} MB free (need >= {need_ram} MB)"),
        });

        let free_disk = self.probe.free_disk_mb(&paths.instance_dir);
        checks.push(DoctorCheck {
            name: "disk".to_string(),
            ok: free_disk >= 1024,
            detail: format!("{free_disk} MB free (need >= 1024 MB)"),
        });

        let adb_ok = self.adb.adb_bin().is_file() || find_adb_binary(None).is_ok();
        checks.push(DoctorCheck {
            name: "adb".to_string(),
            ok: adb_ok,
            detail: if adb_ok {
                format!("found at {}", self.adb.adb_bin().display())
            } else {
                "adb not found in PATH or bundled dir".to_string()
            },
        });

        let flutter_check = if let Some(ref fb) = self.flutter_bin {
            match self.adb.list_flutter_devices(fb) {
                Ok(devs) => DoctorCheck {
                    name: "flutter_devices".to_string(),
                    ok: true,
                    detail: format!("{} device(s) detected", devs.len()),
                },
                Err(e) => DoctorCheck {
                    name: "flutter_devices".to_string(),
                    ok: false,
                    detail: e.to_string(),
                },
            }
        } else {
            DoctorCheck {
                name: "flutter_devices".to_string(),
                ok: false,
                detail: "flutter binary not found in PATH (optional)".to_string(),
            }
        };
        checks.push(flutter_check);

        let base_img = self
            .base_image_override
            .clone()
            .unwrap_or_else(|| paths.base_dir.join("system.img"));
        checks.push(DoctorCheck {
            name: "base_image".to_string(),
            ok: base_img.is_file(),
            detail: if base_img.is_file() {
                format!("present at {}", base_img.display())
            } else {
                format!(
                    "missing at {} (run droidlite setup or install Android 13 x86_64 image)",
                    base_img.display()
                )
            },
        });

        let lock_res = cleanup_stale_lock(&paths.lock_path, &self.pid_checker);
        let (lock_ok, lock_detail) = match lock_res {
            Ok(None) => (true, "no active lockfile".to_string()),
            Ok(Some(l)) => (false, format!("locked by live PID {}", l.host_pid)),
            Err(e) => (false, e.to_string()),
        };
        checks.push(DoctorCheck {
            name: "stale_lock".to_string(),
            ok: lock_ok,
            detail: lock_detail,
        });

        let qemu_ok = self.qemu_bin.is_file() || crate::which_in_path_pub(
            self.qemu_bin
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("qemu-system-x86_64"),
        )
        .is_some();
        checks.push(DoctorCheck {
            name: "qemu".to_string(),
            ok: qemu_ok,
            detail: if qemu_ok {
                format!("found ({})", self.qemu_bin.display())
            } else {
                "qemu-system-x86_64 not found in PATH".to_string()
            },
        });

        let ffmpeg = find_ffmpeg_binary();
        checks.push(DoctorCheck {
            name: "ffmpeg_decoder".to_string(),
            ok: ffmpeg.is_some(),
            detail: match ffmpeg {
                Some(p) => format!("H.264 low-latency decoder ready ({})", p.display()),
                None => "ffmpeg not found in PATH (required for live H.264 video decode)".to_string(),
            },
        });

        let scrcpy = find_scrcpy_server_jar(&paths.data_root);
        checks.push(DoctorCheck {
            name: "scrcpy_server".to_string(),
            ok: scrcpy.is_some(),
            detail: match scrcpy {
                Some(p) => format!("found at {}", p.display()),
                None => format!(
                    "scrcpy-server.jar missing (place in {}/tools/scrcpy-server.jar)",
                    paths.data_root.display()
                ),
            },
        });

        checks
    }
}
