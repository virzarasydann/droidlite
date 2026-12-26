use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::{AdbClient, AdbDeviceState, AdbError, CommandRunner, FlutterDevice};

fn flutter_binary_names() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &["flutter.bat", "flutter.exe"]
    } else {
        &["flutter"]
    }
}

pub fn find_flutter_binary(bundled_dir: Option<&Path>) -> Result<PathBuf, AdbError> {
    let path_var = std::env::var_os("PATH");
    find_flutter_binary_in(path_var.as_deref(), bundled_dir)
}

pub fn find_flutter_binary_in(
    path_var: Option<&OsStr>,
    bundled_dir: Option<&Path>,
) -> Result<PathBuf, AdbError> {
    let names = flutter_binary_names();
    if let Some(raw) = path_var {
        for dir in std::env::split_paths(raw) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    if let Some(bundled) = bundled_dir {
        for name in names {
            let candidate = bundled.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(AdbError::CommandFailed(
        "flutter binary not found in PATH or bundled directory".to_string(),
    ))
}

pub fn wait_for_flutter_device<R: CommandRunner>(
    adb: &AdbClient<R>,
    flutter_bin: &Path,
    serial: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<FlutterDevice, AdbError> {
    let start = Instant::now();
    loop {
        if let Ok(devices) = adb.list_flutter_devices(flutter_bin) {
            if let Some(found) = devices.into_iter().find(|d| d.id == serial) {
                return Ok(found);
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

pub fn cleanup_stale_adb_endpoints<R: CommandRunner>(
    adb: &AdbClient<R>,
    port: u16,
) -> Result<usize, AdbError> {
    let target = format!("127.0.0.1:{port}");
    let devices = adb.list_devices()?;
    if devices
        .iter()
        .any(|(serial, state)| serial == &target && *state == AdbDeviceState::Offline)
    {
        adb.disconnect(port)?;
        return Ok(1);
    }
    Ok(0)
}

pub fn setup_flutter_port_reverses<R: CommandRunner>(
    adb: &AdbClient<R>,
    serial: &str,
    ports: &[u16],
) -> Result<(), AdbError> {
    for &port in ports {
        adb.reverse_tcp(serial, port, port)?;
    }
    Ok(())
}

pub fn build_flutter_run_args(serial: &str, extra_args: &[String]) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("run"),
        OsString::from("-d"),
        OsString::from(serial),
    ];
    for arg in extra_args {
        args.push(OsString::from(arg));
    }
    args
}

pub fn build_flutter_emulator_run_args(serial: &str, extra_args: &[String]) -> Vec<OsString> {
    let mut args = build_flutter_run_args(serial, extra_args);
    let has_impeller_flag = extra_args
        .iter()
        .any(|a| a == "--enable-impeller" || a == "--no-enable-impeller");
    if !has_impeller_flag {
        args.push(OsString::from("--no-enable-impeller"));
    }
    args
}
