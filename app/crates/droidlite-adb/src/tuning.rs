use std::thread;
use std::time::{Duration, Instant};

use crate::{AdbClient, AdbError, CommandRunner};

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
    mut check_alive: impl FnMut() -> Result<(), String>,
) -> Result<(), AdbError> {
    let start = Instant::now();
    loop {
        check_alive().map_err(AdbError::CommandFailed)?;
        if let Ok(out) = adb.shell(serial, &["getprop", "sys.boot_completed"]) {
            if out.trim() == "1" {
                return Ok(());
            }
        }
        if start.elapsed() >= timeout {
            return Err(AdbError::BootTimeout {
                timeout_secs: timeout.as_secs(),
            });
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
    Ok(())
}
