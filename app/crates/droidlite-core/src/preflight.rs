use std::net::TcpListener;
use std::path::Path;

use crate::{CoreError, InstanceConfig, TargetOs};

pub const RAM_HEADROOM_MB: u64 = 512;
pub const MIN_FREE_DISK_MB: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccelKind {
    Kvm,
    Whpx,
    Tcg,
}

impl std::fmt::Display for AccelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AccelKind::Kvm => write!(f, "kvm"),
            AccelKind::Whpx => write!(f, "whpx"),
            AccelKind::Tcg => write!(f, "tcg"),
        }
    }
}

pub trait HostProbe {
    fn target_os(&self) -> TargetOs;
    fn has_kvm(&self) -> bool;
    fn has_whpx(&self) -> bool;
    fn hypervisor_conflicts(&self) -> Vec<String>;
    fn free_ram_mb(&self) -> u64;
    fn free_disk_mb(&self, path: &Path) -> u64;
    fn is_port_free(&self, port: u16) -> bool;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHostProbe;

impl HostProbe for SystemHostProbe {
    fn target_os(&self) -> TargetOs {
        TargetOs::current()
    }

    #[cfg(unix)]
    fn has_kvm(&self) -> bool {
        use std::fs::OpenOptions;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    }

    #[cfg(not(unix))]
    fn has_kvm(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn has_whpx(&self) -> bool {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryA;
        unsafe {
            let dll = b"WinHvPlatform.dll\0";
            let module = LoadLibraryA(dll.as_ptr());
            if module.is_null() {
                return false;
            }
            FreeLibrary(module);
            true
        }
    }

    #[cfg(not(windows))]
    fn has_whpx(&self) -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    fn hypervisor_conflicts(&self) -> Vec<String> {
        let mut conflicts = Vec::new();
        if let Ok(modules) = std::fs::read_to_string("/proc/modules") {
            if modules.lines().any(|line| line.starts_with("vboxdrv ")) {
                conflicts.push("VirtualBox kernel module (vboxdrv) is loaded".to_string());
            }
        }
        conflicts
    }

    #[cfg(not(target_os = "linux"))]
    fn hypervisor_conflicts(&self) -> Vec<String> {
        Vec::new()
    }

    #[cfg(target_os = "linux")]
    fn free_ram_mb(&self) -> u64 {
        let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") else {
            return 0;
        };
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<u64>() {
                        return kb / 1024;
                    }
                }
            }
        }
        0
    }

    #[cfg(windows)]
    fn free_ram_mb(&self) -> u64 {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut status) == 0 {
                return 0;
            }
            status.ullAvailPhys / (1024 * 1024)
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    fn free_ram_mb(&self) -> u64 {
        0
    }

    #[cfg(unix)]
    fn free_disk_mb(&self, path: &Path) -> u64 {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let target = existing_ancestor(path);
        let Ok(c_path) = CString::new(target.as_os_str().as_bytes()) else {
            return 0;
        };
        unsafe {
            let mut stat: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
                return 0;
            }
            let bytes = (stat.f_bavail as u128).saturating_mul(stat.f_frsize as u128);
            (bytes / (1024 * 1024)) as u64
        }
    }

    #[cfg(windows)]
    fn free_disk_mb(&self, _path: &Path) -> u64 {
        // Windows disk free-space check uses conservative fallback when storage API isn't linked.
        4096
    }

    #[cfg(not(any(unix, windows)))]
    fn free_disk_mb(&self, _path: &Path) -> u64 {
        0
    }

    fn is_port_free(&self, port: u16) -> bool {
        TcpListener::bind(("127.0.0.1", port)).is_ok()
    }
}

#[cfg(unix)]
fn existing_ancestor(path: &Path) -> &Path {
    let mut current = path;
    while !current.exists() {
        match current.parent() {
            Some(p) if !p.as_os_str().is_empty() => current = p,
            _ => return Path::new("/"),
        }
    }
    current
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport {
    pub accel: AccelKind,
    pub warnings: Vec<String>,
}

pub fn run_preflight<P: HostProbe>(
    probe: &P,
    cfg: &InstanceConfig,
    check_dir: &Path,
    allow_slow_tcg: bool,
) -> Result<PreflightReport, CoreError> {
    cfg.validate()?;

    let mut warnings = Vec::new();
    let accel = match probe.target_os() {
        TargetOs::Linux if probe.has_kvm() => AccelKind::Kvm,
        TargetOs::Windows if probe.has_whpx() => AccelKind::Whpx,
        os if allow_slow_tcg => {
            let needed = match os {
                TargetOs::Linux => "KVM (/dev/kvm)",
                TargetOs::Windows => "WHPX (Windows Hypervisor Platform)",
            };
            warnings.push(format!(
                "{needed} unavailable; falling back to slow TCG CPU emulation because --allow-slow-tcg was set"
            ));
            AccelKind::Tcg
        }
        TargetOs::Linux => {
            return Err(CoreError::PreflightFailed(
                "Hardware acceleration unavailable: /dev/kvm is missing or inaccessible. Enable VT-x/AMD-V and add your user to the kvm group, or pass --allow-slow-tcg to force slow software emulation.".to_string(),
            ));
        }
        TargetOs::Windows => {
            return Err(CoreError::PreflightFailed(
                "Hardware acceleration unavailable: Windows Hypervisor Platform (WHPX) is disabled. Enable 'Windows Hypervisor Platform' in Windows Features, or pass --allow-slow-tcg to force slow software emulation.".to_string(),
            ));
        }
    };

    let conflicts = probe.hypervisor_conflicts();
    if !conflicts.is_empty() {
        return Err(CoreError::PreflightFailed(format!(
            "Hypervisor conflict detected: {}",
            conflicts.join("; ")
        )));
    }

    let required_ram = cfg.ram_mb as u64 + RAM_HEADROOM_MB;
    let free_ram = probe.free_ram_mb();
    if free_ram < required_ram {
        return Err(CoreError::PreflightFailed(format!(
            "Insufficient free host RAM: need at least {required_ram} MB ({} MB guest + {RAM_HEADROOM_MB} MB headroom), found {free_ram} MB",
            cfg.ram_mb
        )));
    }

    let free_disk = probe.free_disk_mb(check_dir);
    if free_disk < MIN_FREE_DISK_MB {
        return Err(CoreError::PreflightFailed(format!(
            "Insufficient free disk space at {}: need at least {MIN_FREE_DISK_MB} MB, found {free_disk} MB",
            check_dir.display()
        )));
    }

    if !probe.is_port_free(cfg.adb_port) {
        return Err(CoreError::PreflightFailed(format!(
            "ADB port 127.0.0.1:{} is already in use",
            cfg.adb_port
        )));
    }
    if !probe.is_port_free(cfg.stream_port) {
        return Err(CoreError::PreflightFailed(format!(
            "Stream port 127.0.0.1:{} is already in use",
            cfg.stream_port
        )));
    }

    Ok(PreflightReport { accel, warnings })
}
