use std::path::{Path, PathBuf};

use crate::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    Linux,
}

impl TargetOs {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub data_root: PathBuf,
    pub base_dir: PathBuf,
    pub instances_dir: PathBuf,
    pub instance_dir: PathBuf,
    pub config_path: PathBuf,
    pub overlay_path: PathBuf,
    pub lock_path: PathBuf,
    pub snapshot_meta_path: PathBuf,
    pub logs_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve(instance: &str) -> Result<Self, CoreError> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        Self::resolve_with_env(
            instance,
            local_app_data.as_deref(),
            home.as_deref(),
            TargetOs::current(),
        )
    }

    pub fn resolve_with_env(
        instance: &str,
        local_app_data: Option<&Path>,
        home: Option<&Path>,
        target_os: TargetOs,
    ) -> Result<Self, CoreError> {
        if instance.is_empty()
            || instance == "."
            || instance == ".."
            || instance.contains('/')
            || instance.contains('\\')
        {
            return Err(CoreError::InvalidPath(format!(
                "Invalid instance name '{instance}': must be non-empty and contain no path separators"
            )));
        }

        let data_root = match target_os {
            TargetOs::Windows => {
                if let Some(local) = local_app_data {
                    local.join("DroidLite")
                } else if let Some(h) = home {
                    h.join("AppData").join("Local").join("DroidLite")
                } else {
                    return Err(CoreError::InvalidPath(
                        "LOCALAPPDATA environment variable is not set".to_string(),
                    ));
                }
            }
            TargetOs::Linux => {
                if let Some(h) = home {
                    h.join(".local").join("share").join("droidlite")
                } else {
                    return Err(CoreError::InvalidPath(
                        "HOME environment variable is not set".to_string(),
                    ));
                }
            }
        };

        let base_dir = data_root.join("base");
        let instances_dir = data_root.join("instances");
        let instance_dir = instances_dir.join(instance);
        let config_path = instance_dir.join("config.toml");
        let overlay_path = instance_dir.join("userdata.qcow2");
        let lock_path = instance_dir.join("instance.lock");
        let snapshot_meta_path = instance_dir.join("snapshot.toml");
        let logs_dir = data_root.join("logs");

        Ok(Self {
            data_root,
            base_dir,
            instances_dir,
            instance_dir,
            config_path,
            overlay_path,
            lock_path,
            snapshot_meta_path,
            logs_dir,
        })
    }
}
