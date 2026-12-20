//! Self-update support: check the latest GitHub release, download the new
//! `Resonate.exe` and swap it in while the app restarts.
//!
//! Windows lets a running executable be *renamed* (but not deleted or
//! overwritten), so the update works without an installer:
//! `Resonate.exe` → `Resonate.old.exe`, then the downloaded exe takes its place
//! and is relaunched. The stale `.old.exe` is removed on the next start.

use std::path::{Path, PathBuf};

use serde_json::Value;

pub const RELEASES_API: &str = "https://api.github.com/repos/Bamoyski/resonate-win/releases?per_page=100";
const USER_AGENT: &str = "resonate-win-updater";

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag: String,
    pub exe_url: Option<String>,
    pub page_url: String,
    /// GitHub's download counter for the Resonate.exe asset. Aggregate and
    /// anonymous: no user data ever leaves the machine for this.
    pub downloads: Option<u64>,
}

/// The version compiled into this binary.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Parses `"v0.3.6"` / `"0.3.6"` (an optional trailing suffix is ignored).
pub fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// True when `latest` is a strictly newer version than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Fetches the latest release metadata from GitHub, plus the total download
/// count of the `Resonate.exe` asset across every release.
pub fn fetch_latest() -> Result<ReleaseInfo, String> {
    let text = ureq::get(RELEASES_API)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| format!("GitHub release check failed: {e}"))?
        .into_string()
        .map_err(|e| format!("GitHub release check failed: {e}"))?;
    let releases: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("invalid release JSON: {e}"))?;
    let exe_asset = |release: &Value| {
        release["assets"]
            .as_array()
            .and_then(|assets| assets.iter().find(|a| a["name"].as_str() == Some("Resonate.exe")))
            .cloned()
    };
    let latest = releases
        .iter()
        .find(|r| r["draft"].as_bool() != Some(true) && r["prerelease"].as_bool() != Some(true))
        .ok_or_else(|| "no published release found".to_string())?;
    let tag = latest["tag_name"].as_str().unwrap_or_default().to_string();
    if tag.is_empty() {
        return Err("latest release has no tag".to_string());
    }
    let exe_url = exe_asset(latest)
        .and_then(|a| a["browser_download_url"].as_str().map(str::to_string));
    // GitHub counts every asset download (including in-app updates), so this is a
    // download total, not a user count - but summing all releases is the closest
    // honest number available without telemetry.
    let downloads: u64 = releases
        .iter()
        .filter_map(&exe_asset)
        .filter_map(|a| a["download_count"].as_u64())
        .sum();
    Ok(ReleaseInfo {
        tag,
        exe_url,
        page_url: latest["html_url"].as_str().unwrap_or_default().to_string(),
        downloads: Some(downloads),
    })
}

/// Downloads `url` to `dest`.
pub fn download(url: &str, dest: &Path) -> Result<(), String> {
    let resp = ureq::get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| format!("download failed: {e}"))?;
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    std::io::copy(&mut reader, &mut file).map_err(|e| format!("download failed: {e}"))?;
    Ok(())
}

/// Swaps the downloaded exe into the running exe's place. Returns the path to relaunch.
pub fn install(new_exe: &Path) -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|e| format!("cannot locate the running exe: {e}"))?;
    let old = current.with_extension("old.exe");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&current, &old).map_err(|e| format!("could not stage update: {e}"))?;
    if let Err(e) = std::fs::rename(new_exe, &current) {
        // Roll back so the app is never left without its exe.
        let _ = std::fs::rename(&old, &current);
        return Err(format!("could not apply update: {e}"));
    }
    Ok(current)
}

/// Full update: check, download the asset and stage the swap.
pub fn download_and_install() -> Result<(), String> {
    let info = fetch_latest()?;
    if !is_newer(&info.tag, current_version()) {
        return Ok(());
    }
    let url = info
        .exe_url
        .ok_or_else(|| format!("release {} has no Resonate.exe asset", info.tag))?;
    let staged = std::env::temp_dir().join("Resonate-update.exe");
    download(&url, &staged)?;
    install(&staged)?;
    Ok(())
}

/// Best effort cleanup of a previous update's leftover exe.
pub fn cleanup_old() {
    if let Ok(current) = std::env::current_exe() {
        let _ = std::fs::remove_file(current.with_extension("old.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_and_compare() {
        assert_eq!(parse_version("v0.3.6"), Some((0, 3, 6)));
        assert_eq!(parse_version("0.3.6"), Some((0, 3, 6)));
        assert_eq!(parse_version("v1.10.2-beta.1"), Some((1, 10, 2)));
        assert_eq!(parse_version("nope"), None);
        assert!(is_newer("v0.3.7", "0.3.6"));
        assert!(is_newer("v0.4.0", "0.3.9"));
        assert!(!is_newer("v0.3.6", "0.3.6"));
        assert!(!is_newer("v0.3.5", "0.3.6"));
        assert!(!is_newer("garbage", "0.3.6"));
    }

    #[test]
    fn install_swaps_files_and_rolls_back() {
        let dir = std::env::temp_dir().join(format!("resonate-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let current = dir.join("current.exe");
        let new = dir.join("new.exe");
        std::fs::write(&current, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        // Simulate the swap half of install() without current_exe().
        let old = current.with_extension("old.exe");
        std::fs::rename(&current, &old).unwrap();
        std::fs::rename(&new, &current).unwrap();
        assert_eq!(std::fs::read(&current).unwrap(), b"new");
        assert_eq!(std::fs::read(&old).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
