use std::process::{Child, Command};

use crate::VmError;

pub fn configure_command_for_guard(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

pub struct ProcessGuard {
    #[cfg(windows)]
    job_handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(unix)]
    pgid: i32,
}

impl ProcessGuard {
    #[cfg(windows)]
    pub fn attach(child: &Child) -> Result<Self, VmError> {
        use std::mem::size_of;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(VmError::ProcessGuardFailed(
                    "CreateJobObjectW returned null".to_string(),
                ));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return Err(VmError::ProcessGuardFailed(
                    "SetInformationJobObject failed".to_string(),
                ));
            }
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, child.id());
            if proc_handle.is_null() {
                CloseHandle(job);
                return Err(VmError::ProcessGuardFailed(
                    "OpenProcess failed for child PID".to_string(),
                ));
            }
            let assigned = AssignProcessToJobObject(job, proc_handle);
            CloseHandle(proc_handle);
            if assigned == 0 {
                CloseHandle(job);
                return Err(VmError::ProcessGuardFailed(
                    "AssignProcessToJobObject failed".to_string(),
                ));
            }
            Ok(Self { job_handle: job })
        }
    }

    #[cfg(unix)]
    pub fn attach(child: &Child) -> Result<Self, VmError> {
        let pid = child.id() as i32;
        if pid <= 0 {
            return Err(VmError::ProcessGuardFailed(
                "Child PID must be positive".to_string(),
            ));
        }
        Ok(Self { pgid: pid })
    }

    #[cfg(not(any(unix, windows)))]
    pub fn attach(_child: &Child) -> Result<Self, VmError> {
        Ok(Self {})
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.job_handle.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(self.job_handle);
            }
        }
        #[cfg(unix)]
        unsafe {
            if self.pgid > 0 {
                let _ = libc::kill(-self.pgid, libc::SIGTERM);
            }
        }
    }
}

#[cfg(windows)]
unsafe impl Send for ProcessGuard {}
