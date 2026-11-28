//! Small HTTPS helpers (GitHub API, file downloads with progress and SHA-256).

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

pub const USER_AGENT: &str = concat!("FileConverter/", env!("CARGO_PKG_VERSION"));

fn agent(timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(timeout)))
        .timeout_recv_response(Some(Duration::from_secs(timeout)))
        .build()
        .new_agent()
}

pub fn get_text(url: &str) -> Result<String, String> {
    let mut r = agent(20)
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;
    r.body_mut().read_to_string().map_err(|e| e.to_string())
}

pub fn get_json(url: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(&get_text(url)?).map_err(|e| e.to_string())
}

pub struct Cancelled;

/// Download `url` to `dest`, calling `progress(done, total)`. Returns the SHA-256 hex digest.
pub fn download(url: &str, dest: &Path, size_hint: u64, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<String, Result<Cancelled, String>> {
    let r = agent(60).get(url).header("User-Agent", USER_AGENT).call().map_err(|e| Err(e.to_string()))?;
    let total = if size_hint > 0 { size_hint } else { r.body().content_length().unwrap_or(0) };
    let mut reader = r.into_body().into_reader();
    let mut f = std::fs::File::create(dest).map_err(|e| Err(e.to_string()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(f);
            let _ = std::fs::remove_file(dest);
            return Err(Ok(Cancelled));
        }
        let n = reader.read(&mut buf).map_err(|e| Err(e.to_string()))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| Err(e.to_string()))?;
        h.update(&buf[..n]);
        done += n as u64;
        progress(done, total);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
