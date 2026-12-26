use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::image::verify_sha256;
use crate::{CoreError, TargetOs};

pub const DEFAULT_UPDATE_REPO: &str = "virzarasydann/droidlite";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let trimmed = s.trim();
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let (core, pre) = match stripped.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            _ => (stripped, None),
        };
        let mut parts = core.split('.');
        let major = parts
            .next()
            .ok_or_else(|| CoreError::InvalidConfig(format!("Invalid version '{s}'")))?
            .parse::<u64>()
            .map_err(|_| CoreError::InvalidConfig(format!("Invalid major version in '{s}'")))?;
        let minor = parts.next().unwrap_or("0").parse::<u64>().map_err(|_| {
            CoreError::InvalidConfig(format!("Invalid minor version in '{s}'"))
        })?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().map_err(|_| {
            CoreError::InvalidConfig(format!("Invalid patch version in '{s}'"))
        })?;
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            },
            non_eq => non_eq,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    match (SemVer::parse(latest), SemVer::parse(current)) {
        (Ok(l), Ok(c)) => l > c,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfig {
    pub repo: String,
    pub check_on_startup: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            repo: DEFAULT_UPDATE_REPO.to_string(),
            check_on_startup: true,
        }
    }
}

impl UpdateConfig {
    pub fn load_or_default(path: &Path) -> Self {
        let mut cfg = if let Ok(raw) = fs::read_to_string(path) {
            toml::from_str(&raw).unwrap_or_default()
        } else {
            Self::default()
        };
        if let Ok(env_repo) = std::env::var("DROIDLITE_UPDATE_REPO") {
            let trimmed = env_repo.trim();
            if !trimmed.is_empty() {
                cfg.repo = trimmed.to_string();
            }
        }
        cfg
    }

    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::Io(format!("Failed to create {}: {e}", parent.display()))
            })?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| CoreError::InvalidConfig(format!("Failed to serialize update config: {e}")))?;
        fs::write(path, body)
            .map_err(|e| CoreError::Io(format!("Failed to write {}: {e}", path.display())))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_notes: String,
    pub release_url: String,
    pub asset_name: String,
    pub download_url: String,
    pub sha256_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate { current_version: String },
    UpdateAvailable(UpdateInfo),
}

pub trait UpdateHttpClient {
    fn get_text(&self, url: &str) -> Result<String, CoreError>;
    fn download_file(&self, url: &str, dest: &Path) -> Result<(), CoreError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsCurlHttpClient;

impl OsCurlHttpClient {
    fn curl_bin() -> &'static str {
        if cfg!(target_os = "windows") {
            "curl.exe"
        } else {
            "curl"
        }
    }
}

impl UpdateHttpClient for OsCurlHttpClient {
    fn get_text(&self, url: &str) -> Result<String, CoreError> {
        let out = Command::new(Self::curl_bin())
            .args([
                "-fsSL",
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                "User-Agent: DroidLite",
                "--connect-timeout",
                "8",
                "--max-time",
                "60",
                url,
            ])
            .output()
            .map_err(|e| CoreError::Io(format!("Failed to execute curl: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::Io(format!(
                "Update request failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn download_file(&self, url: &str, dest: &Path) -> Result<(), CoreError> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::Io(format!("Failed to create {}: {e}", parent.display()))
            })?;
        }
        let out = Command::new(Self::curl_bin())
            .args([
                "-fsSL",
                "-H",
                "User-Agent: DroidLite",
                "--connect-timeout",
                "8",
                "--max-time",
                "180",
                "-o",
            ])
            .arg(dest)
            .arg(url)
            .output()
            .map_err(|e| CoreError::Io(format!("Failed to execute curl download: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::Io(format!(
                "Download failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
}

pub fn select_asset_for_platform(
    release: &GitHubRelease,
    target_os: TargetOs,
) -> Option<(&ReleaseAsset, Option<&ReleaseAsset>)> {
    let asset = match target_os {
        TargetOs::Windows => release
            .assets
            .iter()
            .find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower.contains("windows") && lower.ends_with(".exe")
            })
            .or_else(|| {
                release.assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.contains("windows") && lower.ends_with(".zip")
                })
            })?,
        TargetOs::Linux => release.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.contains("linux") && !lower.ends_with(".sha256")
        })?,
    };
    let expected_sha_name = format!("{}.sha256", asset.name);
    let sha_asset = release.assets.iter().find(|a| a.name == expected_sha_name);
    Some((asset, sha_asset))
}

pub fn check_for_update<H: UpdateHttpClient>(
    http: &H,
    repo: &str,
    current_version: &str,
    target_os: TargetOs,
) -> Result<UpdateCheckResult, CoreError> {
    let trimmed_repo = repo.trim().trim_matches('/');
    if trimmed_repo.is_empty() || !trimmed_repo.contains('/') {
        return Err(CoreError::InvalidConfig(format!(
            "Invalid GitHub repo '{repo}': expected 'owner/repo'"
        )));
    }
    let url = format!("https://api.github.com/repos/{trimmed_repo}/releases/latest");
    let raw = http.get_text(&url)?;
    let release: GitHubRelease = serde_json::from_str(&raw)
        .map_err(|e| CoreError::InvalidConfig(format!("Invalid GitHub release JSON: {e}")))?;

    if !is_newer_version(&release.tag_name, current_version) {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
        });
    }

    let (asset_name, download_url, sha256_url) = {
        let (asset, sha_asset) = select_asset_for_platform(&release, target_os).ok_or_else(|| {
            CoreError::Io(format!(
                "Release {} has no compatible binary asset for {:?}",
                release.tag_name, target_os
            ))
        })?;
        (
            asset.name.clone(),
            asset.browser_download_url.clone(),
            sha_asset.map(|s| s.browser_download_url.clone()),
        )
    };

    let latest_clean = release
        .tag_name
        .trim()
        .strip_prefix('v')
        .or_else(|| release.tag_name.trim().strip_prefix('V'))
        .unwrap_or(release.tag_name.trim())
        .to_string();

    Ok(UpdateCheckResult::UpdateAvailable(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: latest_clean,
        release_notes: release.body.unwrap_or_default(),
        release_url: release.html_url,
        asset_name,
        download_url,
        sha256_url,
    }))
}

pub fn apply_binary_update(
    current_exe: &Path,
    new_binary: &Path,
    target_os: TargetOs,
) -> Result<PathBuf, CoreError> {
    if !new_binary.is_file() {
        return Err(CoreError::Io(format!(
            "Downloaded update file missing: {}",
            new_binary.display()
        )));
    }
    let backup = PathBuf::from(format!("{}.old", current_exe.display()));
    match target_os {
        TargetOs::Windows => {
            if backup.exists() {
                let _ = fs::remove_file(&backup);
            }
            if current_exe.exists() {
                fs::rename(current_exe, &backup).map_err(|e| {
                    CoreError::Io(format!(
                        "Failed to move running binary {} to backup: {e}",
                        current_exe.display()
                    ))
                })?;
            }
            if let Err(e) = fs::rename(new_binary, current_exe) {
                if let Err(copy_err) = fs::copy(new_binary, current_exe) {
                    let _ = fs::rename(&backup, current_exe);
                    return Err(CoreError::Io(format!(
                        "Failed to install update binary (rename={e}, copy={copy_err})"
                    )));
                }
            }
            Ok(current_exe.to_path_buf())
        }
        TargetOs::Linux => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(new_binary) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(new_binary, perms);
                }
            }
            if let Some(parent) = current_exe.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    CoreError::Io(format!("Failed to create {}: {e}", parent.display()))
                })?;
            }
            if let Err(_) = fs::rename(new_binary, current_exe) {
                fs::copy(new_binary, current_exe).map_err(|e| {
                    CoreError::Io(format!(
                        "Failed to replace binary {}: {e}",
                        current_exe.display()
                    ))
                })?;
            }
            Ok(current_exe.to_path_buf())
        }
    }
}

pub fn cleanup_old_binary_backup(current_exe: &Path) {
    let backup = PathBuf::from(format!("{}.old", current_exe.display()));
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
}

pub fn download_and_apply_update<H: UpdateHttpClient>(
    http: &H,
    info: &UpdateInfo,
    updates_dir: &Path,
    current_exe: &Path,
    target_os: TargetOs,
) -> Result<PathBuf, CoreError> {
    fs::create_dir_all(updates_dir).map_err(|e| {
        CoreError::Io(format!("Failed to create {}: {e}", updates_dir.display()))
    })?;
    let dest = updates_dir.join(&info.asset_name);
    http.download_file(&info.download_url, &dest)?;

    if let Some(ref sha_url) = info.sha256_url {
        let sha_text = http.get_text(sha_url)?;
        let expected_hex = sha_text
            .split_whitespace()
            .next()
            .ok_or_else(|| CoreError::InvalidConfig("Empty .sha256 file".to_string()))?;
        verify_sha256(&dest, expected_hex)?;
    }

    apply_binary_update(current_exe, &dest, target_os)
}
