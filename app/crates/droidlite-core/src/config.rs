use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CoreError;

pub const MIN_RAM_MB: u32 = 1024;
pub const MAX_RAM_MB: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuMode {
    Hardware3d,
    Software2d,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySpec {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

impl DisplaySpec {
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let trimmed = s.trim();
        let (dims, dpi_str) = trimmed.split_once('@').ok_or_else(|| {
            CoreError::InvalidDisplaySpec(format!(
                "Expected '<width>x<height>@<dpi>', got '{trimmed}'"
            ))
        })?;
        let (w_str, h_str) = dims.split_once('x').ok_or_else(|| {
            CoreError::InvalidDisplaySpec(format!(
                "Expected '<width>x<height>@<dpi>', got '{trimmed}'"
            ))
        })?;

        let width: u32 = w_str.parse().map_err(|_| {
            CoreError::InvalidDisplaySpec(format!("Invalid display width '{w_str}' in '{trimmed}'"))
        })?;
        let height: u32 = h_str.parse().map_err(|_| {
            CoreError::InvalidDisplaySpec(format!(
                "Invalid display height '{h_str}' in '{trimmed}'"
            ))
        })?;
        let dpi: u32 = dpi_str.parse().map_err(|_| {
            CoreError::InvalidDisplaySpec(format!("Invalid display DPI '{dpi_str}' in '{trimmed}'"))
        })?;

        if width == 0 || height == 0 || dpi == 0 {
            return Err(CoreError::InvalidDisplaySpec(format!(
                "Display width, height, and DPI must all be > 0, got '{trimmed}'"
            )));
        }

        Ok(Self { width, height, dpi })
    }
}

impl fmt::Display for DisplaySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.dpi)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceConfig {
    pub name: String,
    pub ram_mb: u32,
    pub vcpus: u32,
    pub display: DisplaySpec,
    pub gpu_mode: GpuMode,
    pub adb_port: u16,
    pub stream_port: u16,
    pub base_image_dir: PathBuf,
}

impl InstanceConfig {
    pub fn default_for(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ram_mb: 1536,
            vcpus: 2,
            display: DisplaySpec {
                width: 720,
                height: 1280,
                dpi: 320,
            },
            gpu_mode: GpuMode::Hardware3d,
            adb_port: 5555,
            stream_port: 27183,
            base_image_dir: PathBuf::from("base"),
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.name.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "Instance name must not be empty".to_string(),
            ));
        }
        if self.ram_mb < MIN_RAM_MB || self.ram_mb > MAX_RAM_MB {
            return Err(CoreError::InvalidConfig(format!(
                "RAM must be between {MIN_RAM_MB} and {MAX_RAM_MB} MB, got {} MB",
                self.ram_mb
            )));
        }
        if self.vcpus == 0 {
            return Err(CoreError::InvalidConfig(
                "vCPUs must be at least 1".to_string(),
            ));
        }
        if self.display.width == 0 || self.display.height == 0 || self.display.dpi == 0 {
            return Err(CoreError::InvalidDisplaySpec(format!(
                "Display dimensions and DPI must be > 0, got {}",
                self.display
            )));
        }
        if self.adb_port == 0 {
            return Err(CoreError::InvalidConfig(
                "adb_port must be greater than 0".to_string(),
            ));
        }
        if self.stream_port == 0 {
            return Err(CoreError::InvalidConfig(
                "stream_port must be greater than 0".to_string(),
            ));
        }
        if self.adb_port == self.stream_port {
            return Err(CoreError::InvalidConfig(format!(
                "adb_port and stream_port must be distinct (both are {})",
                self.adb_port
            )));
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, CoreError> {
        let raw = fs::read_to_string(path)
            .map_err(|e| CoreError::Io(format!("Failed to read {}: {e}", path.display())))?;
        let cfg: Self = toml::from_str(&raw).map_err(|e| {
            CoreError::InvalidConfig(format!("Failed to parse {}: {e}", path.display()))
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::Io(format!("Failed to create {}: {e}", parent.display()))
            })?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| CoreError::InvalidConfig(format!("Failed to serialize config: {e}")))?;
        fs::write(path, body)
            .map_err(|e| CoreError::Io(format!("Failed to write {}: {e}", path.display())))
    }
}
