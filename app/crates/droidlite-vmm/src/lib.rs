pub mod process_guard;
pub mod qemu_args;
pub mod qemu_backend;
pub mod qmp;

pub use process_guard::{configure_command_for_guard, ProcessGuard};
pub use qemu_args::build_qemu_args;
pub use qemu_backend::QemuHeadlessBackend;
pub use qmp::{QmpClient, QmpTransport, TcpQmpTransport};
#[cfg(unix)]
pub use qmp::UnixQmpTransport;

use std::path::PathBuf;

use droidlite_core::{AccelKind, InstanceConfig, TargetOs};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QmpEndpoint {
    UnixSocket(PathBuf),
    TcpLoopback { port: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmStartSpec {
    pub qemu_bin: PathBuf,
    pub target_os: TargetOs,
    pub accel: AccelKind,
    pub config: InstanceConfig,
    pub base_image: PathBuf,
    pub overlay_path: PathBuf,
    pub qmp_endpoint: QmpEndpoint,
    pub quick_boot_tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmStatus {
    Stopped,
    Running { pid: u32 },
    Crashed { code: Option<i32> },
}

#[derive(Debug, Error)]
pub enum VmError {
    #[error("Quick Boot snapshots are not supported in hardware3d GPU mode")]
    QuickBootUnsupportedIn3dMode,
    #[error("Failed to attach OS process guard: {0}")]
    ProcessGuardFailed(String),
    #[error("QMP error: {0}")]
    Qmp(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("Invalid VM state: {0}")]
    InvalidState(String),
}

pub trait VmBackend {
    fn start(&mut self, spec: &VmStartSpec) -> Result<u32, VmError>;
    fn stop(&mut self) -> Result<(), VmError>;
    fn kill(&mut self) -> Result<(), VmError>;
    fn save_snapshot(&mut self, tag: &str) -> Result<(), VmError>;
    fn load_snapshot(&mut self, tag: &str) -> Result<(), VmError>;
    fn health_status(&mut self) -> VmStatus;
}
