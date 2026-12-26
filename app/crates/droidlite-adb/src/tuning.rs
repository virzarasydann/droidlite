use std::thread;
use std::time::{Duration, Instant};

use crate::{AdbClient, AdbDeviceState, AdbError, CommandRunner};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDiagSnapshot {
    pub adb_devices_raw: String,
    pub device_state: String,
    pub sys_boot_completed: String,
    pub dev_bootcomplete: String,
    pub bootanim: String,
    pub surfaceflinger: String,
    pub gles_prop: String,
    pub egl_prop: String,
    pub last_shell_error: Option<String>,
    pub logcat_errors: String,
}

impl BootDiagSnapshot {
    pub fn format_full_report(&self) -> String {
        let mut out = String::new();
        out.push_str("=== ADB DEVICES -L ===\n");
        out.push_str(self.adb_devices_raw.trim());
        out.push_str("\n\n=== DEVICE STATE & PROPS ===\n");
        out.push_str(&format!("device_state={}\n", self.device_state));
        out.push_str(&format!("sys.boot_completed={}\n", self.sys_boot_completed));
        out.push_str(&format!("dev.bootcomplete={}\n", self.dev_bootcomplete));
        out.push_str(&format!("init.svc.bootanim={}\n", self.bootanim));
        out.push_str(&format!("init.svc.surfaceflinger={}\n", self.surfaceflinger));
        out.push_str(&format!("ro.kernel.qemu.gles={}\n", self.gles_prop));
        out.push_str(&format!("ro.hardware.egl={}\n", self.egl_prop));
        if let Some(ref err) = self.last_shell_error {
            out.push_str(&format!("last_shell_error={err}\n"));
        }
        out.push_str("\n=== LOGCAT (*:E, last 120) ===\n");
        out.push_str(self.logcat_errors.trim());
        out.push('\n');
        out
    }

    pub fn highlight_error_lines(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 {
            return Vec::new();
        }
        let keywords = [
            "surfaceflinger",
            "egl",
            "vulkan",
            "hwc",
            "androidruntime",
            "zygote",
            "fatal",
            "crash",
            "anr",
            "gralloc",
            "system_server",
        ];
        let mut priority = Vec::new();
        let mut fallback = Vec::new();
        for line in self.logcat_errors.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("---------") {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if keywords.iter().any(|kw| lower.contains(kw)) {
                priority.push(trimmed.to_string());
            } else {
                fallback.push(trimmed.to_string());
            }
        }
        priority.extend(fallback);
        priority.truncate(max_lines);
        priority
    }
}

fn state_label(state: AdbDeviceState) -> &'static str {
    match state {
        AdbDeviceState::Device => "device",
        AdbDeviceState::Unauthorized => "unauthorized",
        AdbDeviceState::Offline => "offline",
        AdbDeviceState::Disconnected => "missing",
    }
}

fn read_prop<R: CommandRunner>(adb: &AdbClient<R>, serial: &str, name: &str) -> String {
    match adb.shell(serial, &["getprop", name]) {
        Ok(out) => {
            let val = out.trim();
            if val.is_empty() {
                "<empty>".to_string()
            } else {
                val.to_string()
            }
        }
        Err(e) => format!("err({e})"),
    }
}

pub fn probe_boot_progress<R: CommandRunner>(adb: &AdbClient<R>, serial: &str) -> String {
    match adb.device_state(serial) {
        Ok(AdbDeviceState::Device) => {
            let boot = read_prop(adb, serial, "sys.boot_completed");
            let anim = read_prop(adb, serial, "init.svc.bootanim");
            let sf = read_prop(adb, serial, "init.svc.surfaceflinger");
            format!("adb=device boot={boot} anim={anim} sf={sf}")
        }
        Ok(other) => format!("adb={}", state_label(other)),
        Err(e) => format!("adb=err({e})"),
    }
}

pub fn collect_boot_diagnostics<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
) -> BootDiagSnapshot {
    let adb_devices_raw = adb
        .list_devices_verbose()
        .unwrap_or_else(|e| format!("err({e})"));
    let state = adb.device_state(serial);
    let device_state = match &state {
        Ok(s) => state_label(*s).to_string(),
        Err(e) => format!("err({e})"),
    };
    let is_device = matches!(state, Ok(AdbDeviceState::Device));
    let (
        sys_boot_completed,
        dev_bootcomplete,
        bootanim,
        surfaceflinger,
        gles_prop,
        egl_prop,
        logcat_errors,
        last_shell_error,
    ) = if is_device {
        let sys_boot = read_prop(adb, serial, "sys.boot_completed");
        let dev_boot = read_prop(adb, serial, "dev.bootcomplete");
        let bootanim = read_prop(adb, serial, "init.svc.bootanim");
        let sf = read_prop(adb, serial, "init.svc.surfaceflinger");
        let gles = read_prop(adb, serial, "ro.kernel.qemu.gles");
        let egl = read_prop(adb, serial, "ro.hardware.egl");
        let (logcat_errors, last_shell_error) =
            match adb.shell(serial, &["logcat", "-d", "-t", "120", "*:E"]) {
                Ok(out) => (out, None),
                Err(e) => (String::new(), Some(e.to_string())),
            };
        (sys_boot, dev_boot, bootanim, sf, gles, egl, logcat_errors, last_shell_error)
    } else {
        let na = "<adb-not-ready>".to_string();
        (
            na.clone(),
            na.clone(),
            na.clone(),
            na.clone(),
            na.clone(),
            na,
            String::new(),
            None,
        )
    };
    BootDiagSnapshot {
        adb_devices_raw,
        device_state,
        sys_boot_completed,
        dev_bootcomplete,
        bootanim,
        surfaceflinger,
        gles_prop,
        egl_prop,
        last_shell_error,
        logcat_errors,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTuningOptions {
    pub disable_animations: bool,
    pub long_screen_timeout: bool,
    pub disable_packages: Vec<String>,
}

impl Default for RuntimeTuningOptions {
    fn default() -> Self {
        Self {
            disable_animations: true,
            long_screen_timeout: true,
            disable_packages: Vec::new(),
        }
    }
}

pub fn wait_for_boot_completed<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), AdbError> {
    wait_for_boot_completed_while(adb, serial, timeout, poll_interval, || Ok(()))
}

pub fn wait_for_boot_completed_while<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    timeout: Duration,
    poll_interval: Duration,
    check_alive: impl FnMut() -> Result<(), String>,
) -> Result<(), AdbError> {
    wait_for_boot_completed_with_diagnostics(
        adb,
        serial,
        timeout,
        poll_interval,
        timeout.saturating_add(Duration::from_secs(1)),
        check_alive,
        |_| {},
    )
}

pub fn wait_for_boot_completed_with_diagnostics<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    timeout: Duration,
    poll_interval: Duration,
    diag_interval: Duration,
    mut check_alive: impl FnMut() -> Result<(), String>,
    mut on_diag: impl FnMut(String),
) -> Result<(), AdbError> {
    let start = Instant::now();
    let mut last_diag = Instant::now();
    let mut last_shell_err;
    loop {
        check_alive().map_err(AdbError::CommandFailed)?;
        match adb.shell(serial, &["getprop", "sys.boot_completed"]) {
            Ok(out) if out.trim() == "1" => return Ok(()),
            Ok(_) => last_shell_err = None,
            Err(e) => last_shell_err = Some(e.to_string()),
        }
        check_alive().map_err(AdbError::CommandFailed)?;
        if start.elapsed() >= timeout {
            return Err(AdbError::BootTimeout {
                timeout_secs: timeout.as_secs(),
            });
        }
        if last_diag.elapsed() >= diag_interval {
            let summary = probe_boot_progress(adb, serial);
            let err_suffix = last_shell_err
                .as_deref()
                .map(|e| format!(" last_err={e}"))
                .unwrap_or_default();
            on_diag(format!(
                "[DIAG {}s] {summary}{err_suffix}",
                start.elapsed().as_secs()
            ));
            last_diag = Instant::now();
        }
        thread::sleep(poll_interval);
    }
}

pub fn apply_runtime_tuning<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    opts: &RuntimeTuningOptions,
) -> Result<(), AdbError> {
    if opts.disable_animations {
        adb.shell(serial, &["settings", "put", "global", "window_animation_scale", "0"])?;
        adb.shell(serial, &["settings", "put", "global", "transition_animation_scale", "0"])?;
        adb.shell(serial, &["settings", "put", "global", "animator_duration_scale", "0"])?;
    }
    if opts.long_screen_timeout {
        adb.shell(
            serial,
            &["settings", "put", "system", "screen_off_timeout", "2147483647"],
        )?;
    }
    for pkg in &opts.disable_packages {
        adb.shell(serial, &["pm", "disable-user", "--user", "0", pkg])?;
    }
    Ok(())
}

pub fn wait_for_system_ui_ready<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<bool, AdbError> {
    let start = Instant::now();
    loop {
        if let Ok(out) = adb.shell(serial, &["getprop", "dev.bootcomplete"]) {
            if out.trim() == "1" {
                if let Ok(win) = adb.shell(serial, &["dumpsys", "window", "displays"]) {
                    if win.contains("mCurrentFocus") || win.contains("Display:") {
                        return Ok(true);
                    }
                }
            }
        }
        if start.elapsed() >= timeout {
            return Ok(false);
        }
        thread::sleep(poll_interval);
    }
}

pub fn apply_flutter_performance_tuning<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
) -> Result<(), AdbError> {
    apply_runtime_tuning(adb, serial, &RuntimeTuningOptions::default())?;
    adb.shell(
        serial,
        &["settings", "put", "global", "stay_on_while_plugged_in", "7"],
    )?;
    adb.shell(serial, &["setprop", "debug.hwui.renderer", "skiagl"])?;
    // Best-effort optional settings: stripped AOSP images may omit verifier or ANR toggles.
    let _ = adb.shell(
        serial,
        &["settings", "put", "global", "verifier_verify_adb_installs", "0"],
    );
    let _ = adb.shell(
        serial,
        &["settings", "put", "global", "package_verifier_enable", "0"],
    );
    let _ = adb.shell(
        serial,
        &["settings", "put", "secure", "anr_show_background", "0"],
    );
    let _ = adb.shell(serial, &["wm", "dismiss-keyguard"]);
    Ok(())
}
