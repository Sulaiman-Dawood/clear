//! Automatic updates from GitHub Releases.
//!
//! Checks `Sulaiman-Dawood/clear` on GitHub for a newer release, downloads the
//! Windows x64 NSIS setup executable to a temporary file, verifies its size and
//! PE header, and runs it silently (`/S /UPDATE /R`) so Clear updates itself
//! and relaunches automatically.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use crate::popup::Mode;
use crate::{guard, AppState};

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/Sulaiman-Dawood/clear/releases/latest";
const ALLOWED_DOWNLOAD_PREFIX: &str = "https://github.com/Sulaiman-Dawood/clear/releases/download/";
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(12);
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    /// "idle", "checking", "up-to-date", "available", "downloading", "installing", or "error".
    pub state: String,
    pub latest_version: Option<String>,
    pub message: String,
    #[serde(skip_serializing)]
    pub asset_url: Option<String>,
    #[serde(skip_serializing)]
    pub asset_size: u64,
    #[serde(skip_serializing)]
    pub downloaded_path: Option<PathBuf>,
}

impl UpdateStatus {
    pub fn idle() -> Self {
        Self { state: "idle".into(), ..Default::default() }
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Parse a `"v1.2.3"` or `"1.2.3"` version string into `(major, minor, patch)`.
pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` when `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn select_windows_asset(assets: &[GitHubAsset]) -> Option<&GitHubAsset> {
    let valid = |a: &&GitHubAsset| a.browser_download_url.starts_with(ALLOWED_DOWNLOAD_PREFIX);
    assets
        .iter()
        .filter(valid)
        .find(|a| a.name.to_ascii_lowercase().ends_with("_x64-setup.exe"))
        .or_else(|| {
            assets
                .iter()
                .filter(valid)
                .find(|a| a.name.to_ascii_lowercase().ends_with("-setup.exe"))
        })
        .or_else(|| {
            assets
                .iter()
                .filter(valid)
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        })
}

fn set_status(app: &AppHandle, status: UpdateStatus) {
    let state = app.state::<AppState>();
    *guard(&state.update) = status.clone();
    let _ = app.emit_to("settings", "update-status", status);
}

fn current_version(app: &AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Query GitHub Releases for the latest version and update cached state.
pub async fn check(app: &AppHandle) -> Result<UpdateStatus, String> {
    let current = current_version(app);
    let http = app.state::<AppState>().http.clone();

    let mut checking = guard(&app.state::<AppState>().update).clone();
    checking.state = "checking".into();
    checking.message = "Checking GitHub for updates…".into();
    set_status(app, checking);

    let resp = http
        .get(LATEST_RELEASE_API)
        .header("User-Agent", format!("Clear/{current}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Couldn't reach GitHub: {e}"))?;

    if !resp.status().is_success() {
        let code = resp.status();
        let err = format!("GitHub returned {code} while checking for updates.");
        set_status(app, UpdateStatus { state: "error".into(), message: err.clone(), ..Default::default() });
        return Err(err);
    }

    let release: GitHubRelease = resp
        .json()
        .await
        .map_err(|e| format!("Couldn't read GitHub release info: {e}"))?;

    if release.draft || release.prerelease || !is_newer(&release.tag_name, &current) {
        let status = UpdateStatus {
            state: "up-to-date".into(),
            latest_version: Some(current.clone()),
            message: format!("You're on the latest version ({current})."),
            ..Default::default()
        };
        set_status(app, status.clone());
        return Ok(status);
    }

    let version = release.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let Some(asset) = select_windows_asset(&release.assets) else {
        let err = format!("Release {version} has no Windows installer yet.");
        set_status(app, UpdateStatus {
            state: "error".into(),
            latest_version: Some(version),
            message: err.clone(),
            ..Default::default()
        });
        return Err(err);
    };

    let status = UpdateStatus {
        state: "available".into(),
        latest_version: Some(version.clone()),
        message: format!("Version {version} is available."),
        asset_url: Some(asset.browser_download_url.clone()),
        asset_size: asset.size,
        downloaded_path: None,
    };
    set_status(app, status.clone());
    Ok(status)
}

fn is_allowed_host(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    matches!(
        url.host_str(),
        Some(h) if h == "github.com" || h.ends_with(".githubusercontent.com")
    )
}

fn temp_installer_path(version: &str) -> PathBuf {
    let safe: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    std::env::temp_dir().join(format!("Clear-update-{safe}.exe"))
}

/// Download the pending update installer to `%TEMP%` and verify its integrity.
async fn download(app: &AppHandle, version: &str, url: &str, expected_size: u64) -> Result<PathBuf, String> {
    if !url.starts_with(ALLOWED_DOWNLOAD_PREFIX) {
        return Err("Refused to download update from an unexpected URL.".into());
    }
    let current = current_version(app);
    let http = app.state::<AppState>().http.clone();

    set_status(
        app,
        UpdateStatus {
            state: "downloading".into(),
            latest_version: Some(version.to_string()),
            message: format!("Downloading version {version}…"),
            asset_url: Some(url.to_string()),
            asset_size: expected_size,
            downloaded_path: None,
        },
    );

    let resp = http
        .get(url)
        .header("User-Agent", format!("Clear/{current}"))
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .map_err(|e| format!("Download failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download failed ({}).", resp.status()));
    }
    if !is_allowed_host(resp.url()) {
        return Err("Update redirected to an untrusted host.".into());
    }

    let final_path = temp_installer_path(version);
    let tmp_path = final_path.with_extension("exe.tmp");
    let file = std::fs::File::create(&tmp_path).map_err(|e| format!("Couldn't save update: {e}"))?;
    let mut writer = BufWriter::new(file);
    let mut stream = resp.bytes_stream();
    let mut total: u64 = 0;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;

    let write_res: Result<(), String> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("Download interrupted: {e}"))?;
            if magic_len < 2 {
                let take = (2 - magic_len).min(chunk.len());
                magic[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
                magic_len += take;
                if magic_len == 2 && &magic != b"MZ" {
                    return Err("Downloaded update is not a valid Windows installer.".into());
                }
            }
            writer.write_all(&chunk).map_err(|e| format!("Couldn't save update: {e}"))?;
            total += chunk.len() as u64;
        }
        writer.flush().map_err(|e| format!("Couldn't save update: {e}"))?;
        if magic_len < 2 || &magic != b"MZ" {
            return Err("Downloaded update is not a valid Windows installer.".into());
        }
        if expected_size > 0 && total != expected_size {
            return Err("Downloaded update size did not match GitHub release.".into());
        }
        Ok(())
    }
    .await;

    drop(writer);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let _ = std::fs::remove_file(&final_path);
    std::fs::rename(&tmp_path, &final_path).map_err(|e| format!("Couldn't stage update: {e}"))?;
    Ok(final_path)
}

/// Launch the downloaded NSIS installer silently in update+relaunch mode and
/// exit Clear so the installer can replace `clear.exe` cleanly.
fn launch_installer(app: &AppHandle, installer: &Path, version: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        set_status(
            app,
            UpdateStatus {
                state: "installing".into(),
                latest_version: Some(version.to_string()),
                message: format!("Installing version {version}… Clear will restart."),
                downloaded_path: Some(installer.to_path_buf()),
                ..Default::default()
            },
        );
        // Tauri's NSIS installer natively supports:
        // /S = silent, /UPDATE = preserve user data & update in place, /R = relaunch after update.
        std::process::Command::new(installer)
            .args(["/S", "/UPDATE", "/R"])
            .spawn()
            .map_err(|e| format!("Couldn't start installer: {e}"))?;
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            app.exit(0);
        });
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (app, installer, version);
        Err("Automatic installation is only supported on Windows.".into())
    }
}

/// Download (if needed) and install the available update right away.
pub async fn install_now(app: &AppHandle) -> Result<(), String> {
    let status = {
        let s = guard(&app.state::<AppState>().update).clone();
        if s.asset_url.is_some() && s.latest_version.is_some() {
            s
        } else {
            check(app).await?
        }
    };
    let Some(version) = status.latest_version else {
        return Err("Clear is already up to date.".into());
    };
    let Some(url) = status.asset_url else {
        return Err("Clear is already up to date.".into());
    };
    let installer = match status.downloaded_path.filter(|p| p.exists()) {
        Some(p) => p,
        None => match download(app, &version, &url, status.asset_size).await {
            Ok(p) => p,
            Err(e) => {
                set_status(
                    app,
                    UpdateStatus {
                        state: "error".into(),
                        latest_version: Some(version),
                        message: e.clone(),
                        asset_url: Some(url),
                        asset_size: status.asset_size,
                        downloaded_path: None,
                    },
                );
                return Err(e);
            }
        },
    };
    launch_installer(app, &installer, &version)
}

fn is_app_idle(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    !state.busy.load(Ordering::SeqCst)
        && !state.direct_running.load(Ordering::SeqCst)
        && guard(&state.popup).mode == Mode::Hidden
}

/// Start the background auto-update loop. Runs silently in the background:
/// checks on startup and every 4 hours, downloads any newer GitHub release,
/// waits until Clear is idle, and installs + relaunches automatically.
pub fn spawn_background_loop(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_CHECK_DELAY).await;
        loop {
            let enabled = guard(&app.state::<AppState>().settings).auto_update;
            if enabled {
                if let Ok(status) = check(&app).await {
                    // Only auto-install in release builds so `npm run tauri dev`
                    // doesn't overwrite an installed copy while developing.
                    if !cfg!(debug_assertions) && status.state == "available" {
                        if let (Some(version), Some(url)) = (status.latest_version, status.asset_url) {
                            if let Ok(installer) = download(&app, &version, &url, status.asset_size).await {
                                // Wait until the user isn't mid-popup or mid-shortcut.
                                for _ in 0..150 {
                                    if is_app_idle(&app) {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                }
                                if is_app_idle(&app)
                                    && guard(&app.state::<AppState>().settings).auto_update
                                {
                                    let _ = launch_installer(&app, &installer, &version);
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(is_newer("v1.1.2", "1.1.1"));
        assert!(is_newer("v1.2.0", "1.1.9"));
        assert!(is_newer("v2.0.0", "1.9.9"));
        assert!(is_newer("1.1.2", "1.1.1"));
        assert!(!is_newer("v1.1.1", "1.1.1"));
        assert!(!is_newer("v1.1.0", "1.1.1"));
        assert!(!is_newer("v1.0.9", "1.1.0"));
        assert!(!is_newer("not-a-version", "1.1.1"));
    }

    #[test]
    fn picks_windows_nsis_installer_asset() {
        let assets = vec![
            GitHubAsset {
                name: "Clear_1.2.0_x64-setup.exe".into(),
                browser_download_url: "https://github.com/Sulaiman-Dawood/clear/releases/download/v1.2.0/Clear_1.2.0_x64-setup.exe".into(),
                size: 2_000_000,
            },
            GitHubAsset {
                name: "checksums.txt".into(),
                browser_download_url: "https://github.com/Sulaiman-Dawood/clear/releases/download/v1.2.0/checksums.txt".into(),
                size: 128,
            },
        ];
        assert_eq!(
            select_windows_asset(&assets).map(|a| a.name.as_str()),
            Some("Clear_1.2.0_x64-setup.exe")
        );
    }

    #[test]
    fn rejects_untrusted_download_urls() {
        let assets = vec![GitHubAsset {
            name: "Clear_1.2.0_x64-setup.exe".into(),
            browser_download_url: "https://evil.example.com/Clear_1.2.0_x64-setup.exe".into(),
            size: 2_000_000,
        }];
        assert!(select_windows_asset(&assets).is_none());
    }
}
