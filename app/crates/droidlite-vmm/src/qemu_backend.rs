use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use droidlite_core::GpuMode;

use crate::{
    build_qemu_args, configure_command_for_guard, ProcessGuard, QmpClient, QmpEndpoint,
    QmpTransport, TcpQmpTransport, VmBackend, VmError, VmStartSpec, VmStatus,
};

enum AnyQmpClient {
    Tcp(QmpClient<TcpQmpTransport>),
    #[cfg(unix)]
    Unix(QmpClient<crate::UnixQmpTransport>),
}

impl AnyQmpClient {
    fn system_powerdown(&mut self) -> Result<(), VmError> {
        match self {
            AnyQmpClient::Tcp(c) => c.system_powerdown(),
            #[cfg(unix)]
            AnyQmpClient::Unix(c) => c.system_powerdown(),
        }
    }

    fn quit(&mut self) -> Result<(), VmError> {
        match self {
            AnyQmpClient::Tcp(c) => c.quit(),
            #[cfg(unix)]
            AnyQmpClient::Unix(c) => c.quit(),
        }
    }

    fn savevm(&mut self, tag: &str) -> Result<(), VmError> {
        match self {
            AnyQmpClient::Tcp(c) => c.savevm(tag).map(|_| ()),
            #[cfg(unix)]
            AnyQmpClient::Unix(c) => c.savevm(tag).map(|_| ()),
        }
    }

    fn loadvm(&mut self, tag: &str) -> Result<(), VmError> {
        match self {
            AnyQmpClient::Tcp(c) => c.loadvm(tag).map(|_| ()),
            #[cfg(unix)]
            AnyQmpClient::Unix(c) => c.loadvm(tag).map(|_| ()),
        }
    }
}

fn connect_qmp_with_retry(endpoint: &QmpEndpoint) -> Result<AnyQmpClient, VmError> {
    let mut last_err = VmError::Qmp("QMP socket not ready".to_string());
    for _ in 0..40 {
        match endpoint {
            QmpEndpoint::TcpLoopback { port } => match TcpQmpTransport::connect_loopback(*port) {
                Ok(t) => return handshake_any(t).map(AnyQmpClient::Tcp),
                Err(e) => last_err = e,
            },
            #[cfg(unix)]
            QmpEndpoint::UnixSocket(path) => match crate::UnixQmpTransport::connect(path) {
                Ok(t) => return handshake_any(t).map(AnyQmpClient::Unix),
                Err(e) => last_err = e,
            },
            #[cfg(not(unix))]
            QmpEndpoint::UnixSocket(path) => {
                return Err(VmError::Qmp(format!(
                    "Unix QMP sockets are unsupported on this OS: {}",
                    path.display()
                )));
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(last_err)
}

fn handshake_any<T: QmpTransport>(transport: T) -> Result<QmpClient<T>, VmError> {
    let mut client = QmpClient::new(transport);
    client.handshake()?;
    Ok(client)
}

#[derive(Default)]
pub struct QemuHeadlessBackend {
    child: Option<Child>,
    guard: Option<ProcessGuard>,
    qmp: Option<AnyQmpClient>,
    gpu_mode: Option<GpuMode>,
}

impl QemuHeadlessBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VmBackend for QemuHeadlessBackend {
    fn start(&mut self, spec: &VmStartSpec) -> Result<u32, VmError> {
        if self.child.is_some() {
            return Err(VmError::InvalidState("VM is already running".to_string()));
        }
        let args = build_qemu_args(spec)?;
        let mut cmd = Command::new(&spec.qemu_bin);
        if let Some(parent) = spec.qemu_bin.parent() {
            if parent.is_dir() {
                cmd.current_dir(parent);
                let mut paths = vec![parent.to_path_buf()];
                if let Some(existing) = std::env::var_os("PATH") {
                    paths.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
        }
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure_command_for_guard(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| VmError::Io(format!("Failed to spawn {}: {e}", spec.qemu_bin.display())))?;
        let guard = match ProcessGuard::attach(&child) {
            Ok(g) => g,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let pid = child.id();
        let qmp = match connect_qmp_with_retry(&spec.qmp_endpoint) {
            Ok(client) => client,
            Err(e) => {
                drop(guard);
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        self.gpu_mode = Some(spec.config.gpu_mode);
        self.guard = Some(guard);
        self.qmp = Some(qmp);
        self.child = Some(child);
        Ok(pid)
    }

    fn stop(&mut self) -> Result<(), VmError> {
        if let Some(qmp) = self.qmp.as_mut() {
            let _ = qmp.system_powerdown();
            thread::sleep(Duration::from_millis(200));
            let _ = qmp.quit();
        }
        if let Some(mut child) = self.child.take() {
            for _ in 0..20 {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        self.qmp = None;
        self.guard = None;
        self.gpu_mode = None;
        Ok(())
    }

    fn kill(&mut self) -> Result<(), VmError> {
        self.qmp = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.guard = None;
        self.gpu_mode = None;
        Ok(())
    }

    fn save_snapshot(&mut self, tag: &str) -> Result<(), VmError> {
        if self.gpu_mode == Some(GpuMode::Hardware3d) {
            return Err(VmError::QuickBootUnsupportedIn3dMode);
        }
        let qmp = self
            .qmp
            .as_mut()
            .ok_or_else(|| VmError::InvalidState("VM is not running".to_string()))?;
        qmp.savevm(tag)
    }

    fn load_snapshot(&mut self, tag: &str) -> Result<(), VmError> {
        if self.gpu_mode == Some(GpuMode::Hardware3d) {
            return Err(VmError::QuickBootUnsupportedIn3dMode);
        }
        let qmp = self
            .qmp
            .as_mut()
            .ok_or_else(|| VmError::InvalidState("VM is not running".to_string()))?;
        qmp.loadvm(tag)
    }

    fn health_status(&mut self) -> VmStatus {
        let Some(child) = self.child.as_mut() else {
            return VmStatus::Stopped;
        };
        match child.try_wait() {
            Ok(None) => VmStatus::Running { pid: child.id() },
            Ok(Some(status)) => {
                let code = status.code();
                self.child = None;
                self.qmp = None;
                self.guard = None;
                VmStatus::Crashed { code }
            }
            Err(_) => VmStatus::Crashed { code: None },
        }
    }
}
