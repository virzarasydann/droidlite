use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageFileEntry {
    pub name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageManifest {
    pub version: String,
    pub android_api: u32,
    pub arch: String,
    pub files: Vec<ImageFileEntry>,
}

pub fn verify_sha256(path: &Path, expected_hex: &str) -> Result<(), CoreError> {
    let file = File::open(path)
        .map_err(|e| CoreError::Io(format!("Failed to open {}: {e}", path.display())))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|e| CoreError::Io(format!("Failed to read {}: {e}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let actual = bytes_to_hex(&digest);
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(CoreError::ChecksumMismatch { expected, actual });
    }
    Ok(())
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub trait OverlayRunner {
    fn run_qemu_img(&self, args: &[String]) -> Result<(), CoreError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsOverlayRunner;

impl OverlayRunner for OsOverlayRunner {
    fn run_qemu_img(&self, args: &[String]) -> Result<(), CoreError> {
        run_qemu_img_at(Path::new("qemu-img"), args)
    }
}

#[derive(Debug, Clone)]
pub struct CustomOverlayRunner(pub std::path::PathBuf);

impl OverlayRunner for CustomOverlayRunner {
    fn run_qemu_img(&self, args: &[String]) -> Result<(), CoreError> {
        run_qemu_img_at(&self.0, args)
    }
}

fn run_qemu_img_at(bin: &Path, args: &[String]) -> Result<(), CoreError> {
    let output = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| CoreError::OverlayFailed(format!("Failed to spawn {}: {e}", bin.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CoreError::OverlayFailed(format!(
            "qemu-img exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(())
}

pub fn create_qcow2_overlay<R: OverlayRunner>(
    runner: &R,
    base_path: &Path,
    overlay_path: &Path,
    size_gb: u32,
) -> Result<(), CoreError> {
    if size_gb == 0 {
        return Err(CoreError::OverlayFailed(
            "Overlay size_gb must be greater than 0".to_string(),
        ));
    }
    let args = vec![
        "create".to_string(),
        "-f".to_string(),
        "qcow2".to_string(),
        "-F".to_string(),
        "qcow2".to_string(),
        "-b".to_string(),
        base_path.to_string_lossy().into_owned(),
        overlay_path.to_string_lossy().into_owned(),
        format!("{size_gb}G"),
    ];
    runner.run_qemu_img(&args)
}

pub fn reset_overlay<R: OverlayRunner>(
    runner: &R,
    base_path: &Path,
    overlay_path: &Path,
    size_gb: u32,
    snapshot_meta_path: &Path,
) -> Result<(), CoreError> {
    if overlay_path.exists() {
        fs::remove_file(overlay_path).map_err(|e| {
            CoreError::Io(format!(
                "Failed to remove overlay {}: {e}",
                overlay_path.display()
            ))
        })?;
    }
    if snapshot_meta_path.exists() {
        fs::remove_file(snapshot_meta_path).map_err(|e| {
            CoreError::Io(format!(
                "Failed to remove snapshot metadata {}: {e}",
                snapshot_meta_path.display()
            ))
        })?;
    }
    create_qcow2_overlay(runner, base_path, overlay_path, size_gb)
}
