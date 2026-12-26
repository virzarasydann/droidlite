use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::CoreError;

const MAX_RETAINED_OLD_DIRS: usize = 29;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

#[cfg(windows)]
pub fn local_datetime_now() -> LocalDateTime {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };
    LocalDateTime {
        year: i32::from(st.wYear),
        month: u32::from(st.wMonth),
        day: u32::from(st.wDay),
        hour: u32::from(st.wHour),
        minute: u32::from(st.wMinute),
        second: u32::from(st.wSecond),
    }
}

#[cfg(unix)]
pub fn local_datetime_now() -> LocalDateTime {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    LocalDateTime {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
    }
}

#[cfg(not(any(unix, windows)))]
pub fn local_datetime_now() -> LocalDateTime {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    if m <= 2 {
        y += 1;
    }
    LocalDateTime {
        year: y as i32,
        month: m,
        day: d,
        hour: sod / 3600,
        minute: (sod % 3600) / 60,
        second: sod % 60,
    }
}

pub fn format_datetime_folder(dt: LocalDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

pub fn format_log_timestamp(dt: LocalDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

pub fn prune_old_log_dirs(logs_dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                Some((name, path))
            } else {
                None
            }
        })
        .collect();
    if dirs.len() <= keep {
        return;
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = dirs.len() - keep;
    for (_, path) in dirs.into_iter().take(remove_count) {
        let _ = fs::remove_dir_all(path);
    }
}

pub struct SessionLogger {
    session_dir: PathBuf,
    log_path: PathBuf,
    file: Mutex<File>,
}

impl SessionLogger {
    pub fn create_in(logs_dir: &Path) -> Result<Self, CoreError> {
        fs::create_dir_all(logs_dir).map_err(|e| {
            CoreError::Io(format!(
                "Failed creating logs dir {}: {e}",
                logs_dir.display()
            ))
        })?;
        prune_old_log_dirs(logs_dir, MAX_RETAINED_OLD_DIRS);
        let label = format_datetime_folder(local_datetime_now());
        Self::create_with_label(logs_dir, &label)
    }

    pub fn create_with_label(logs_dir: &Path, base_label: &str) -> Result<Self, CoreError> {
        fs::create_dir_all(logs_dir).map_err(|e| {
            CoreError::Io(format!(
                "Failed creating logs dir {}: {e}",
                logs_dir.display()
            ))
        })?;
        let mut suffix = 1u32;
        let session_dir = loop {
            let candidate_name = if suffix == 1 {
                base_label.to_string()
            } else {
                format!("{base_label}-{suffix}")
            };
            let candidate = logs_dir.join(candidate_name);
            if !candidate.exists() {
                match fs::create_dir(&candidate) {
                    Ok(()) => break candidate,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(CoreError::Io(format!(
                            "Failed creating session log dir {}: {e}",
                            candidate.display()
                        )));
                    }
                }
            }
            suffix = suffix.saturating_add(1);
        };
        let log_path = session_dir.join("session.log");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| {
                CoreError::Io(format!("Failed opening log file {}: {e}", log_path.display()))
            })?;
        Ok(Self {
            session_dir,
            log_path,
            file: Mutex::new(file),
        })
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn session_log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn log(&self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let ts = format_log_timestamp(local_datetime_now());
        if let Ok(mut file) = self.file.lock() {
            let _ = writeln!(file, "[{ts}] {trimmed}");
            let _ = file.flush();
        }
    }

    pub fn write_artifact(&self, filename: &str, content: &str) -> Result<PathBuf, CoreError> {
        let path = self.session_dir.join(filename);
        fs::write(&path, content).map_err(|e| {
            CoreError::Io(format!(
                "Failed writing log artifact {}: {e}",
                path.display()
            ))
        })?;
        Ok(path)
    }
}
