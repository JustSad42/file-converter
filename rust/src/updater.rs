//! Automatic updates from GitHub Releases (the same release feed as before).

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::net;

pub const UPDATE_REPO: &str = "JustSad42/file-converter";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub notes: String,
}

pub fn configured() -> bool {
    !UPDATE_REPO.trim().is_empty()
}

fn parse_version(text: &str) -> Vec<u64> {
    let mut v: Vec<u64> = text
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|p| p.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0))
        .collect();
    while v.len() < 3 {
        v.push(0);
    }
    v
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    parse_version(remote) > parse_version(local)
}

/// Info about a newer release, or None if this copy is up to date.
pub fn check() -> Result<Option<UpdateInfo>, String> {
    let rel = net::get_json(&format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest"))
        .map_err(|e| format!("Couldn't reach the update server ({e})."))?;
    let version = rel.get("tag_name").and_then(Value::as_str).unwrap_or("");
    if version.is_empty() || !is_newer(version, VERSION) {
        return Ok(None);
    }
    for a in rel.get("assets").and_then(Value::as_array).into_iter().flatten() {
        let name = a.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
        if name.starts_with("fileconverter-setup") && name.ends_with(".exe") {
            let digest = a.get("digest").and_then(Value::as_str).unwrap_or("");
            let notes: String = rel.get("body").and_then(Value::as_str).unwrap_or("").trim().chars().take(600).collect();
            return Ok(Some(UpdateInfo {
                version: version.trim_start_matches(['v', 'V']).to_string(),
                url: a.get("browser_download_url").and_then(Value::as_str).unwrap_or("").to_string(),
                size: a.get("size").and_then(Value::as_u64).unwrap_or(0),
                sha256: digest.strip_prefix("sha256:").unwrap_or("").to_lowercase(),
                notes,
            }));
        }
    }
    Ok(None)
}

/// Download the new installer to the temp folder and verify its checksum.
pub fn download(info: &UpdateInfo, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<PathBuf, String> {
    let dest = std::env::temp_dir().join(format!("FileConverter-Setup-{}.exe", info.version));
    let sha = match net::download(&info.url, &dest, info.size, progress, cancel) {
        Ok(s) => s,
        Err(Ok(net::Cancelled)) => return Err("cancelled".into()),
        Err(Err(e)) => {
            let _ = std::fs::remove_file(&dest);
            return Err(format!("Download failed ({e})."));
        }
    };
    // Never run an installer we couldn't verify.
    if info.sha256.is_empty() {
        let _ = std::fs::remove_file(&dest);
        return Err("That release has no checksum, so it wasn't installed.".into());
    }
    if sha != info.sha256 {
        let _ = std::fs::remove_file(&dest);
        return Err("The download was damaged (checksum mismatch). Please try again.".into());
    }
    Ok(dest)
}

/// Run the installer silently; it closes this app, upgrades it and starts it again.
pub fn install(installer: &std::path::Path) {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let _ = std::process::Command::new(installer)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/RELAUNCH=1"])
        .creation_flags(DETACHED_PROCESS)
        .spawn();
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::is_newer("v4.0.1", "4.0.0"));
        assert!(!super::is_newer("3.0.2", "4.0.0"));
    }
}
