//! Conversion history (last 500 results) with undo. Same history.json as the earlier Python version.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::settings::config_dir;
#[cfg(windows)]
use crate::winutil::{recycle, restore_from_recycle_bin};

const LIMIT: usize = 500;
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Entry {
    pub id: String,
    pub batch: String,
    pub time: String,
    pub sources: Vec<String>,
    pub out: String,
    pub note: String,
    pub recycled: bool,
    pub size_in: u64,
    pub size_out: u64,
    pub undone: bool,
}

fn file() -> PathBuf {
    config_dir().join("history.json")
}

fn read() -> Vec<Entry> {
    std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write(entries: &[Entry]) {
    let start = entries.len().saturating_sub(LIMIT);
    let _ = std::fs::create_dir_all(config_dir());
    let tmp = config_dir().join("history.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(&entries[start..]).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, file());
    }
}

fn hex_id() -> String {
    format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..))
}

pub fn new_batch() -> String {
    format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), &hex_id()[..6])
}

/// Called by the runner after each successful conversion (any thread).
pub fn record(batch: &str, sources: &[PathBuf], out: &Path, note: &str, recycled: bool) {
    let size_in = sources.iter().filter_map(|s| std::fs::metadata(s).ok()).map(|m| m.len()).sum();
    let entry = Entry {
        id: hex_id(),
        batch: batch.to_string(),
        time: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        sources: sources.iter().map(|s| s.to_string_lossy().into_owned()).collect(),
        out: out.to_string_lossy().into_owned(),
        note: note.to_string(),
        recycled,
        size_in,
        size_out: std::fs::metadata(out).map(|m| m.len()).unwrap_or(0),
        undone: false,
    };
    let _g = LOCK.lock();
    let mut entries = read();
    entries.push(entry);
    write(&entries);
}

/// Newest first.
pub fn load() -> Vec<Entry> {
    let _g = LOCK.lock();
    let mut e = read();
    e.reverse();
    e
}

pub fn clear() {
    let _g = LOCK.lock();
    write(&[]);
}

/// Undo conversions: move their results to the Recycle Bin and restore recycled originals.
/// Returns (results removed, originals restored, problems).
#[cfg(windows)]
pub fn undo(ids: &std::collections::HashSet<String>) -> (usize, usize, Vec<String>) {
    let (mut removed, mut restored, mut problems) = (0, 0, vec![]);
    let _g = LOCK.lock();
    let mut entries = read();
    let mut outs_done = std::collections::HashSet::new();
    for e in entries.iter_mut() {
        if !ids.contains(&e.id) || e.undone {
            continue;
        }
        let out = PathBuf::from(&e.out);
        if !outs_done.contains(&e.out) && out.exists() && !e.sources.contains(&e.out) {
            if recycle(std::slice::from_ref(&out)) {
                removed += 1;
            } else {
                problems.push(format!("Couldn't remove {}", crate::formats::file_name(&out)));
            }
        }
        outs_done.insert(e.out.clone());
        if e.recycled {
            for s in &e.sources {
                let p = PathBuf::from(s);
                if !p.exists() {
                    if restore_from_recycle_bin(&p) {
                        restored += 1;
                    } else {
                        problems.push(format!("Couldn't find {} in the Recycle Bin", crate::formats::file_name(&p)));
                    }
                }
            }
        }
        e.undone = true;
    }
    write(&entries);
    (removed, restored, problems)
}
