pub mod discovery;
pub mod flutter;
pub mod tuning;

pub use discovery::{find_adb_binary, find_adb_binary_in, find_adb_binary_with_sdk};
pub use flutter::{
    build_flutter_emulator_run_args, build_flutter_run_args, cleanup_stale_adb_endpoints,
    find_flutter_binary, find_flutter_binary_in, setup_flutter_port_reverses,
    wait_for_flutter_device,
};
pub use tuning::{
    apply_flutter_performance_tuning, apply_runtime_tuning, collect_boot_diagnostics,
    probe_boot_progress, wait_for_boot_completed, wait_for_boot_completed_while,
    wait_for_boot_completed_with_diagnostics, wait_for_system_ui_ready, BootDiagSnapshot,
    RuntimeTuningOptions,
};

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait CommandRunner {
    fn run(&self, program: &Path, args: &[OsString]) -> Result<CommandOutput, AdbError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsCommandRunner;

impl CommandRunner for OsCommandRunner {
    fn run(&self, program: &Path, args: &[OsString]) -> Result<CommandOutput, AdbError> {
        let mut cmd = Command::new(program);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let output = cmd.args(args).output().map_err(|e| {
            AdbError::CommandFailed(format!("Failed to execute {}: {e}", program.display()))
        })?;
        Ok(CommandOutput {
            status_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdbDeviceState {
    Device,
    Unauthorized,
    Offline,
    Disconnected,
}

impl AdbDeviceState {
    pub fn user_message(self) -> &'static str {
        match self {
            AdbDeviceState::Device => "Connected and authorized",
            AdbDeviceState::Unauthorized => {
                "Device unauthorized. Click \"Always allow\" on the emulator screen to trust this host."
            }
            AdbDeviceState::Offline => "Device is offline; reconnect or restart the emulator.",
            AdbDeviceState::Disconnected => "Device is disconnected.",
        }
    }
}

impl fmt::Display for AdbDeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.user_message())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlutterDevice {
    pub id: String,
    pub name: String,
    #[serde(alias = "targetPlatform", default)]
    pub target_platform: String,
}

#[derive(Debug, Error)]
pub enum AdbError {
    #[error("adb binary not found in PATH or bundled directory")]
    NotFound,
    #[error("Invalid APK path: {0}")]
    InvalidApk(String),
    #[error("Device {serial} is unauthorized. Click \"Always allow\" on the emulator screen.")]
    Unauthorized { serial: String },
    #[error("Timed out waiting for Android boot completion after {timeout_secs}s")]
    BootTimeout { timeout_secs: u64 },
    #[error("Command failed: {0}")]
    CommandFailed(String),
}

pub struct AdbClient<R: CommandRunner> {
    adb_bin: PathBuf,
    runner: R,
}

impl<R: CommandRunner> AdbClient<R> {
    pub fn new(adb_bin: PathBuf, runner: R) -> Self {
        Self { adb_bin, runner }
    }

    pub fn runner(&self) -> &R {
        &self.runner
    }

    pub fn adb_bin(&self) -> &Path {
        &self.adb_bin
    }

    pub fn start_server(&self) -> Result<(), AdbError> {
        let args = vec![OsString::from("start-server")];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb start-server failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn connect_with_retry(
        &self,
        port: u16,
        attempts: u32,
        delay: std::time::Duration,
    ) -> Result<AdbDeviceState, AdbError> {
        let _ = self.start_server();
        let mut last = AdbDeviceState::Disconnected;
        for idx in 0..attempts.max(1) {
            match self.connect(port) {
                Ok(state @ (AdbDeviceState::Device | AdbDeviceState::Unauthorized)) => {
                    return Ok(state);
                }
                Ok(state) => last = state,
                Err(_) if idx + 1 < attempts => {}
                Err(e) => return Err(e),
            }
            if idx + 1 < attempts {
                std::thread::sleep(delay);
            }
        }
        Ok(last)
    }

    pub fn connect(&self, port: u16) -> Result<AdbDeviceState, AdbError> {
        let serial = format!("127.0.0.1:{port}");
        let args = vec![OsString::from("connect"), OsString::from(&serial)];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb connect failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        self.device_state(&serial)
    }

    pub fn disconnect(&self, port: u16) -> Result<(), AdbError> {
        let serial = format!("127.0.0.1:{port}");
        let args = vec![OsString::from("disconnect"), OsString::from(&serial)];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb disconnect failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn list_devices(&self) -> Result<Vec<(String, AdbDeviceState)>, AdbError> {
        let args = vec![OsString::from("devices")];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb devices failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        let mut devices = Vec::new();
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("List of devices") {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let (Some(dev_serial), Some(status)) = (parts.next(), parts.next()) else {
                continue;
            };
            let state = match status {
                "device" => AdbDeviceState::Device,
                "unauthorized" => AdbDeviceState::Unauthorized,
                "offline" => AdbDeviceState::Offline,
                _ => AdbDeviceState::Disconnected,
            };
            devices.push((dev_serial.to_string(), state));
        }
        Ok(devices)
    }

    pub fn list_devices_verbose(&self) -> Result<String, AdbError> {
        let args = vec![OsString::from("devices"), OsString::from("-l")];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb devices -l failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    pub fn device_state(&self, serial: &str) -> Result<AdbDeviceState, AdbError> {
        let devices = self.list_devices()?;
        Ok(devices
            .into_iter()
            .find(|(s, _)| s == serial)
            .map(|(_, state)| state)
            .unwrap_or(AdbDeviceState::Disconnected))
    }

    pub fn install_apk(&self, serial: &str, apk_path: &Path) -> Result<(), AdbError> {
        let is_apk = apk_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("apk"));
        if !is_apk {
            return Err(AdbError::InvalidApk(format!(
                "Expected a .apk file, got '{}'",
                apk_path.display()
            )));
        }
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("install"),
            OsString::from("-r"),
            OsString::from("-t"),
            apk_path.as_os_str().to_os_string(),
        ];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb install failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn shell(&self, serial: &str, cmd_args: &[&str]) -> Result<String, AdbError> {
        let mut args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("shell"),
        ];
        for arg in cmd_args {
            args.push(OsString::from(arg));
        }
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb shell failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    pub fn push(&self, serial: &str, local_path: &Path, remote_path: &str) -> Result<(), AdbError> {
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("push"),
            local_path.as_os_str().to_os_string(),
            OsString::from(remote_path),
        ];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb push failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn forward_tcp_to_localabstract(
        &self,
        serial: &str,
        local_port: u16,
        abstract_name: &str,
    ) -> Result<(), AdbError> {
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("forward"),
            OsString::from(format!("tcp:{local_port}")),
            OsString::from(format!("localabstract:{abstract_name}")),
        ];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb forward failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn reverse_tcp(
        &self,
        serial: &str,
        remote_port: u16,
        local_port: u16,
    ) -> Result<(), AdbError> {
        let args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("reverse"),
            OsString::from(format!("tcp:{remote_port}")),
            OsString::from(format!("tcp:{local_port}")),
        ];
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb reverse failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    pub fn emu_command(&self, serial: &str, emu_args: &[&str]) -> Result<String, AdbError> {
        let mut args = vec![
            OsString::from("-s"),
            OsString::from(serial),
            OsString::from("emu"),
        ];
        for arg in emu_args {
            args.push(OsString::from(arg));
        }
        let out = self.runner.run(&self.adb_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "adb emu failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }

    pub fn list_flutter_devices(&self, flutter_bin: &Path) -> Result<Vec<FlutterDevice>, AdbError> {
        let args = vec![OsString::from("devices"), OsString::from("--machine")];
        let out = self.runner.run(flutter_bin, &args)?;
        if out.status_code != 0 {
            return Err(AdbError::CommandFailed(format!(
                "flutter devices failed ({}): {}",
                out.status_code,
                out.stderr.trim()
            )));
        }
        serde_json::from_str(&out.stdout).map_err(|e| {
            AdbError::CommandFailed(format!("Failed to parse flutter devices JSON: {e}"))
        })
    }
}
