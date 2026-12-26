pub mod config;
pub mod image;
pub mod lock;
pub mod logging;
pub mod paths;
pub mod preflight;
pub mod snapshot;
pub mod updater;

pub use config::{DisplaySpec, GpuMode, InstanceConfig};
pub use image::{
    create_qcow2_overlay, reset_overlay, verify_sha256, CustomOverlayRunner, ImageFileEntry,
    ImageManifest, OsOverlayRunner, OverlayRunner,
};
pub use lock::{
    acquire_lock, cleanup_stale_lock, release_lock, InstanceLock, PidChecker, SystemPidChecker,
};
pub use logging::{
    format_datetime_folder, format_log_timestamp, local_datetime_now, prune_old_log_dirs,
    LocalDateTime, SessionLogger,
};
pub use paths::{AppPaths, TargetOs};
pub use preflight::{run_preflight, AccelKind, HostProbe, PreflightReport, SystemHostProbe};
pub use snapshot::{evaluate_snapshot_compatibility, SnapshotDecision, SnapshotMeta};
pub use updater::{
    apply_binary_update, check_for_update, cleanup_old_binary_backup, download_and_apply_update,
    is_newer_version, select_asset_for_platform, GitHubRelease, OsCurlHttpClient, ReleaseAsset,
    SemVer, UpdateCheckResult, UpdateConfig, UpdateHttpClient, UpdateInfo, DEFAULT_UPDATE_REPO,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("Invalid display spec: {0}")]
    InvalidDisplaySpec(String),
    #[error("Invalid path: {0}")]
    InvalidPath(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("Checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("Overlay operation failed: {0}")]
    OverlayFailed(String),
    #[error("Instance is already locked by live PID {pid}")]
    InstanceLocked { pid: u32 },
    #[error("Preflight check failed: {0}")]
    PreflightFailed(String),
}
