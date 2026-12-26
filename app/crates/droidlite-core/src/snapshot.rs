use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{CoreError, DisplaySpec, GpuMode, InstanceConfig};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub tag: String,
    pub base_sha256: String,
    pub ram_mb: u32,
    pub vcpus: u32,
    pub display: DisplaySpec,
    pub gpu_mode: GpuMode,
}

impl SnapshotMeta {
    pub fn load(path: &Path) -> Result<Self, CoreError> {
        let raw = fs::read_to_string(path)
            .map_err(|e| CoreError::Io(format!("Failed to read {}: {e}", path.display())))?;
        toml::from_str(&raw).map_err(|e| {
            CoreError::InvalidConfig(format!("Invalid snapshot metadata {}: {e}", path.display()))
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::Io(format!("Failed to create {}: {e}", parent.display()))
            })?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| {
            CoreError::InvalidConfig(format!("Failed to serialize snapshot metadata: {e}"))
        })?;
        fs::write(path, body)
            .map_err(|e| CoreError::Io(format!("Failed to write {}: {e}", path.display())))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotDecision {
    UseSnapshot,
    ColdBootAndInvalidate { reason: String },
}

pub fn evaluate_snapshot_compatibility(
    meta: &SnapshotMeta,
    cfg: &InstanceConfig,
    base_sha: &str,
) -> SnapshotDecision {
    if cfg.gpu_mode != GpuMode::Software2d || meta.gpu_mode != GpuMode::Software2d {
        return SnapshotDecision::ColdBootAndInvalidate {
            reason: "Quick Boot snapshots are only supported in software2d GPU mode".to_string(),
        };
    }
    if !meta.base_sha256.eq_ignore_ascii_case(base_sha.trim()) {
        return SnapshotDecision::ColdBootAndInvalidate {
            reason: format!(
                "Base image SHA-256 changed (snapshot={}, current={})",
                meta.base_sha256, base_sha
            ),
        };
    }
    if meta.ram_mb != cfg.ram_mb {
        return SnapshotDecision::ColdBootAndInvalidate {
            reason: format!(
                "RAM changed (snapshot={} MB, current={} MB)",
                meta.ram_mb, cfg.ram_mb
            ),
        };
    }
    if meta.vcpus != cfg.vcpus {
        return SnapshotDecision::ColdBootAndInvalidate {
            reason: format!(
                "vCPU count changed (snapshot={}, current={})",
                meta.vcpus, cfg.vcpus
            ),
        };
    }
    if meta.display != cfg.display {
        return SnapshotDecision::ColdBootAndInvalidate {
            reason: format!(
                "Display changed (snapshot={}, current={})",
                meta.display, cfg.display
            ),
        };
    }
    SnapshotDecision::UseSnapshot
}
