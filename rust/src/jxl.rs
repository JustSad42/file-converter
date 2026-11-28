//! JPEG XL for archive compression, using the official libjxl tools (cjxl / djxl).
//! They're downloaded on first use into %LOCALAPPDATA%\FileConverter\jxl, checked against a fixed SHA-256.
//!
//! - Lossless: the JPEG is repacked about 20% smaller and can be turned back into the exact same file,
//!   byte for byte. Every result is proven that way before it replaces anything.
//! - Lossy: re-encoded at the chosen quality; much smaller, keeps EXIF and the colour profile.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

use crate::net;
use crate::settings::local_dir;

const URL: &str = "https://github.com/libjxl/libjxl/releases/download/v0.13.0/jxl-x64-windows-static.zip";
const SHA256: &str = "e394519c05ea9e5b83947f89b40afbf1ea7c631a608406c5de945a4c5bdcdcb7";
pub const DOWNLOAD_MB: u64 = 9;
const NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

pub fn app_dir() -> PathBuf {
    local_dir().join("jxl")
}

/// (cjxl, djxl), from the app's own copy or the PATH.
pub fn tools() -> Option<(PathBuf, PathBuf)> {
    let own = app_dir();
    let mut dirs = vec![own];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| (d.join("cjxl.exe"), d.join("djxl.exe"))).find(|(c, d)| c.is_file() && d.is_file())
}

pub fn available() -> bool {
    tools().is_some()
}

/// Download the libjxl tools (about 9 MB). Verifies the SHA-256 before anything is unpacked.
pub fn download(progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<(), String> {
    let dir = app_dir();
    let parent = dir.parent().unwrap_or(Path::new(".")).to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let zip_path = parent.join("jxl-download.zip");
    let result = (|| -> Result<(), String> {
        let sha = match net::download(URL, &zip_path, 0, progress, cancel) {
            Ok(s) => s,
            Err(Ok(net::Cancelled)) => return Err("cancelled".into()),
            Err(Err(e)) => return Err(format!("couldn't download the JPEG XL tools ({e})")),
        };
        if sha != SHA256 {
            return Err("the JPEG XL tools download was damaged (checksum mismatch)".into());
        }
        let staging = parent.join("jxl-new");
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(staging.join("licenses")).map_err(|e| e.to_string())?;
        let mut z = zip::ZipArchive::new(std::fs::File::open(&zip_path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        for i in 0..z.len() {
            let mut entry = z.by_index(i).map_err(|e| e.to_string())?;
            let full = entry.name().replace('\\', "/");
            let name = full.rsplit('/').next().unwrap_or("").to_string();
            let target = if (name == "cjxl.exe" || name == "djxl.exe") && full.contains("/bin/") {
                staging.join(&name)
            } else if full.contains("/licenses/") && !name.is_empty() && !entry.is_dir() {
                staging.join("licenses").join(&name) // BSD licence of libjxl and its parts
            } else {
                continue;
            };
            let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        }
        if !staging.join("cjxl.exe").is_file() || !staging.join("djxl.exe").is_file() {
            return Err("the JPEG XL tools download didn't contain the expected files".into());
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&staging, &dir).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_file(&zip_path);
    result
}

fn run(exe: &Path, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let out = Command::new(exe)
        .args(args)
        .creation_flags(NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| format!("couldn't start {}: {e}", crate::formats::file_name(exe)))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("JPEG XL encoder failed").chars().take(200).collect())
    }
}

/// Repack a JPEG losslessly into `out`, then prove it turns back into the identical file.
pub fn encode_lossless(src: &Path, out: &Path) -> Result<(), String> {
    let (cjxl, djxl) = tools().ok_or("the JPEG XL tools aren't installed")?;
    run(&cjxl, &[src.as_os_str(), out.as_os_str(), "--lossless_jpeg=1".as_ref(), "-e".as_ref(), "7".as_ref(), "--quiet".as_ref()])?;
    let back = std::env::temp_dir().join(format!("fc-jxl-check-{}.jpg", fastrand::u64(..)));
    let r = run(&djxl, &[out.as_os_str(), back.as_os_str(), "--quiet".as_ref()]).and_then(|_| {
        let a = std::fs::read(src).map_err(|e| e.to_string())?;
        let b = std::fs::read(&back).map_err(|e| e.to_string())?;
        if a == b {
            Ok(())
        } else {
            Err("check failed: the JPEG XL didn't turn back into the identical JPEG".into())
        }
    });
    let _ = std::fs::remove_file(&back);
    if r.is_err() {
        let _ = std::fs::remove_file(out);
    }
    r
}

/// Re-encode a picture as JPEG XL at `quality` (same scale as JPEG), then check it decodes.
pub fn encode_lossy(src: &Path, out: &Path, quality: i64) -> Result<(), String> {
    let (cjxl, djxl) = tools().ok_or("the JPEG XL tools aren't installed")?;
    let q = quality.clamp(30, 99).to_string();
    run(&cjxl, &[src.as_os_str(), out.as_os_str(), "--lossless_jpeg=0".as_ref(), "-q".as_ref(), q.as_ref(), "-e".as_ref(), "7".as_ref(), "--quiet".as_ref()])?;
    let r = run(&djxl, &[out.as_os_str(), "--disable_output".as_ref(), "--quiet".as_ref()]).map_err(|e| format!("check failed: {e}"));
    if r.is_err() {
        let _ = std::fs::remove_file(out);
    }
    r
}
