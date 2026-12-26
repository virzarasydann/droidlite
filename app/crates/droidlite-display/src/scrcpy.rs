use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use droidlite_adb::{AdbClient, CommandRunner};

use crate::DisplayError;

pub const SCRCPY_REMOTE_JAR: &str = "/data/local/tmp/scrcpy-server.jar";
pub const SCRCPY_VERSION: &str = "2.7";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayConfig {
    pub serial: String,
    pub stream_port: u16,
    pub max_size: u32,
    pub bit_rate: u32,
    pub max_fps: u32,
    pub server_jar: PathBuf,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            serial: "127.0.0.1:5555".to_string(),
            stream_port: 27183,
            max_size: 1280,
            bit_rate: 4_000_000,
            max_fps: 30,
            server_jar: PathBuf::from("scrcpy-server.jar"),
        }
    }
}

impl DisplayConfig {
    pub fn for_flutter_smooth(serial: String, stream_port: u16, server_jar: PathBuf) -> Self {
        Self {
            serial,
            stream_port,
            max_size: 720,
            bit_rate: 1_500_000,
            max_fps: 24,
            server_jar,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrcpySession {
    pub local_port: u16,
    pub launch_args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStreamHeader {
    pub codec_id: u32,
    pub width: u32,
    pub height: u32,
}

pub fn build_scrcpy_launch_args(cfg: &DisplayConfig) -> Vec<String> {
    vec![
        format!("CLASSPATH={SCRCPY_REMOTE_JAR}"),
        "app_process".to_string(),
        "/".to_string(),
        "com.genymobile.scrcpy.Server".to_string(),
        SCRCPY_VERSION.to_string(),
        "tunnel_forward=true".to_string(),
        "audio=false".to_string(),
        "control=true".to_string(),
        "send_device_meta=true".to_string(),
        "send_codec_meta=true".to_string(),
        "send_frame_meta=true".to_string(),
        format!("max_size={}", cfg.max_size),
        format!("video_bit_rate={}", cfg.bit_rate),
        format!("max_fps={}", cfg.max_fps),
        "cleanup=false".to_string(),
        "power_off_on_close=false".to_string(),
    ]
}

pub fn find_scrcpy_server_jar(data_root: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("scrcpy-server.jar"));
            candidates.push(dir.join("tools").join("scrcpy-server.jar"));
        }
    }
    candidates.push(data_root.join("tools").join("scrcpy-server.jar"));
    candidates.push(data_root.join("base").join("scrcpy-server.jar"));
    candidates.push(PathBuf::from("/usr/share/scrcpy/scrcpy-server"));
    candidates.push(PathBuf::from("/usr/local/share/scrcpy/scrcpy-server"));
    candidates.into_iter().find(|p| p.is_file())
}

pub fn start_scrcpy_session<R: CommandRunner>(
    adb: &AdbClient<R>,
    cfg: &DisplayConfig,
) -> Result<ScrcpySession, DisplayError> {
    adb.push(&cfg.serial, &cfg.server_jar, SCRCPY_REMOTE_JAR)
        .map_err(|e| DisplayError::Io(e.to_string()))?;
    adb.forward_tcp_to_localabstract(&cfg.serial, cfg.stream_port, "scrcpy")
        .map_err(|e| DisplayError::Io(e.to_string()))?;
    Ok(ScrcpySession {
        local_port: cfg.stream_port,
        launch_args: build_scrcpy_launch_args(cfg),
    })
}

pub struct ScrcpyServerProcess {
    child: Option<Child>,
}

impl ScrcpyServerProcess {
    pub fn spawn(adb_bin: &Path, serial: &str, launch_args: &[String]) -> Result<Self, DisplayError> {
        Self::spawn_with_logs(adb_bin, serial, launch_args, |_| {})
    }

    pub fn spawn_with_logs(
        adb_bin: &Path,
        serial: &str,
        launch_args: &[String],
        on_log: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, DisplayError> {
        use std::io::{BufRead, BufReader};
        let mut cmd = Command::new(adb_bin);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .args(launch_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| DisplayError::Io(format!("Failed to launch scrcpy-server via adb: {e}")))?;

        let cb = std::sync::Arc::new(on_log);
        if let Some(stdout) = child.stdout.take() {
            let cb_out = std::sync::Arc::clone(&cb);
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        cb_out(format!("[STREAM] {trimmed}"));
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let cb_err = std::sync::Arc::clone(&cb);
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        cb_err(format!("[STREAM] {trimmed}"));
                    }
                }
            });
        }
        Ok(Self { child: Some(child) })
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ScrcpyServerProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn parse_scrcpy_video_header(bytes: &[u8]) -> Result<VideoStreamHeader, DisplayError> {
    if bytes.len() < 12 {
        return Err(DisplayError::InvalidHeader(format!(
            "Expected at least 12 bytes for scrcpy video header, got {}",
            bytes.len()
        )));
    }
    let codec_id = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let width = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let height = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if width == 0 || height == 0 {
        return Err(DisplayError::InvalidHeader(format!(
            "Invalid video stream dimensions: {width}x{height}"
        )));
    }
    Ok(VideoStreamHeader {
        codec_id,
        width,
        height,
    })
}
