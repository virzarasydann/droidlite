use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceLock {
    pub host_pid: u32,
    pub qemu_pid: Option<u32>,
    pub adb_port: u16,
    pub stream_port: u16,
}

pub trait PidChecker {
    fn is_alive(&self, pid: u32) -> bool;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPidChecker;

impl PidChecker for SystemPidChecker {
    #[cfg(unix)]
    fn is_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        Path::new(&format!("/proc/{pid}")).exists()
    }

    #[cfg(windows)]
    fn is_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE as u32
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn is_alive(&self, _pid: u32) -> bool {
        false
    }
}

pub fn cleanup_stale_lock<P: PidChecker>(
    lock_path: &Path,
    pids: &P,
) -> Result<Option<InstanceLock>, CoreError> {
    if !lock_path.exists() {
        return Ok(None);
    }
    let raw = match fs::read_to_string(lock_path) {
        Ok(content) => content,
        Err(e) => {
            return Err(CoreError::Io(format!(
                "Failed to read lockfile {}: {e}",
                lock_path.display()
            )));
        }
    };
    let existing: InstanceLock = match toml::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            // Corrupted lockfile cannot represent a verified live process; remove it.
            let _ = fs::remove_file(lock_path);
            return Ok(None);
        }
    };
    let host_alive = pids.is_alive(existing.host_pid);
    let qemu_alive = existing.qemu_pid.is_some_and(|p| pids.is_alive(p));
    if host_alive || qemu_alive {
        return Ok(Some(existing));
    }
    fs::remove_file(lock_path).map_err(|e| {
        CoreError::Io(format!(
            "Failed to remove stale lockfile {}: {e}",
            lock_path.display()
        ))
    })?;
    Ok(None)
}

pub fn acquire_lock<P: PidChecker>(
    lock_path: &Path,
    lock: &InstanceLock,
    pids: &P,
) -> Result<(), CoreError> {
    if let Some(existing) = cleanup_stale_lock(lock_path, pids)? {
        let pid = if pids.is_alive(existing.host_pid) {
            existing.host_pid
        } else {
            existing.qemu_pid.unwrap_or(existing.host_pid)
        };
        return Err(CoreError::InstanceLocked { pid });
    }
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| CoreError::Io(format!("Failed to create {}: {e}", parent.display())))?;
    }
    let body = toml::to_string_pretty(lock)
        .map_err(|e| CoreError::Io(format!("Failed to serialize lockfile: {e}")))?;
    fs::write(lock_path, body)
        .map_err(|e| CoreError::Io(format!("Failed to write {}: {e}", lock_path.display())))
}

pub fn release_lock(lock_path: &Path) -> Result<(), CoreError> {
    if lock_path.exists() {
        fs::remove_file(lock_path).map_err(|e| {
            CoreError::Io(format!(
                "Failed to remove lockfile {}: {e}",
                lock_path.display()
            ))
        })?;
    }
    Ok(())
}
