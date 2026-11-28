//! Archive compression: point it at folders you keep (photos, videos, recordings, documents) and it
//! re-encodes everything that can be stored much smaller, replacing each original only after the new
//! file has been checked.
//!
//! - Videos (H.264, MPEG-2, WMV, Motion JPEG...) -> AV1 (graphics card when there is one), audio copied.
//! - JPEG photos -> AVIF; PNG/BMP/TIFF -> lossless WebP (checked pixel for pixel); WAV/AIFF -> FLAC; PDFs compressed.
//! - A result is kept only if it's clearly smaller. Dates and photo metadata are kept.
//! - Originals go to the Recycle Bin, or to an "_Originals (File Converter)" folder on drives where the Bin
//!   would delete them for good. Nothing is ever deleted permanently.
//! - Remembers what it has done, so re-runs only look at new files. Can run by itself when the PC is idle.

use std::collections::{BTreeMap, HashMap};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::formats::{ext_lower, file_name, human_size, plural, stem, unique_path, VIDEO_IN};
use crate::images::{self, ArchiveImageError};
use crate::media::{self, Control, MediaError};
use crate::settings::{config_dir, local_dir, ArchiveOptions, PdfOptions, Settings};
use crate::{heic, jxl, pdf, winutil, ziparch};

pub const ORIGINALS_DIR: &str = "_Originals (File Converter)";
const TMP_TAG: &str = ".fcarchive";

// ======================================================================= plan

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    Video,
    Photo,
    Heic,
    Graphic,
    Audio,
    Pdf,
    Zip,
}

impl Action {
    pub const ALL: [Action; 7] = [Action::Video, Action::Photo, Action::Heic, Action::Graphic, Action::Audio, Action::Pdf, Action::Zip];

    pub fn label(self) -> &'static str {
        match self {
            Action::Video => "Videos",
            Action::Photo => "Photos",
            Action::Heic => "iPhone photos (HEIC)",
            Action::Graphic => "Screenshots & graphics",
            Action::Audio => "Lossless audio",
            Action::Pdf => "PDFs",
            Action::Zip => "ZIP files",
        }
    }

    pub fn becomes(self, o: &ArchiveOptions) -> &'static str {
        match self {
            Action::Video => "AV1",
            Action::Heic => "JPEG XL",
            Action::Audio if o.audio_format == "opus" => "Opus",
            Action::Photo => match o.photo_format.as_str() {
                "jxl_lossless" => "lossless JPEG XL",
                "jxl" => "JPEG XL",
                _ => "AVIF",
            },
            Action::Graphic => "lossless WebP",
            Action::Audio => "FLAC (lossless)",
            Action::Pdf => "compressed PDF",
            Action::Zip => "ZIP, photos inside compressed",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct VideoPlan {
    pub duration: f64,
    pub vindex: i64,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub interlaced: bool,
    pub audio: Vec<(String, u64)>, // codec, bits per second
    pub subs: Vec<String>,
    pub ext: &'static str,
    /// a screen recording: encoded with settings for text and still content
    pub screen: bool,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub root: PathBuf,
    pub path: PathBuf,
    pub size: u64,
    pub action: Action,
    pub est_out: u64,
    pub est_secs: f64,
    pub video: Option<VideoPlan>,
    /// the estimates before past runs adjusted them (what's learned from)
    pub base_out: u64,
    pub base_secs: f64,
}

/// A file that was looked at and left alone (or failed), with the reason.
#[derive(Clone, Debug)]
pub struct Note {
    pub path: PathBuf,
    pub size: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub roots: Vec<PathBuf>,
    pub items: Vec<Item>,
    pub kept: Vec<Note>,
    pub remembered: usize,
    pub encoder: String,
    pub est_secs: f64,
    /// the settings it was scanned with (what each kind of file becomes)
    pub opts: ArchiveOptions,
    /// videos encoded at the same time (2 on NVIDIA cards)
    pub lanes: usize,
    /// the quality check is on and this FFmpeg can do it
    pub quality_check: bool,
    /// where the space goes, per folder
    pub space: Vec<FolderSpace>,
    /// estimates were adjusted from earlier runs
    pub learned: bool,
}

/// Kinds of file for the space chart.
pub const SPACE_KINDS: [&str; 6] = ["Videos", "Photos", "Audio", "Documents", "Archives", "Other"];

/// What takes the space in one folder, and how much compressing would save.
#[derive(Clone, Debug, Default)]
pub struct FolderSpace {
    pub folder: PathBuf,
    /// bytes per SPACE_KINDS
    pub bytes: [u64; 6],
    pub saving: u64,
}

impl FolderSpace {
    pub fn total(&self) -> u64 {
        self.bytes.iter().sum()
    }
}

fn space_kind(path: &Path) -> usize {
    let e = ext_lower(path);
    let e = e.as_str();
    if VIDEO_IN.contains(&e) {
        0
    } else if PHOTO_EXT.contains(&e) || GRAPHIC_EXT.contains(&e) || EFFICIENT_IMG.contains(&e) || matches!(e, "gif" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "psd") {
        1
    } else if AUDIO_EXT.contains(&e) || LOSSLESS_EXT.contains(&e) || matches!(e, "mp3" | "aac" | "ogg" | "opus" | "wma") {
        2
    } else if matches!(e, "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "rtf" | "odt" | "ods" | "epub" | "md" | "csv") {
        3
    } else if matches!(e, "zip" | "rar" | "7z" | "tar" | "gz" | "iso") {
        4
    } else {
        5
    }
}

impl ScanResult {
    pub fn total_in(&self) -> u64 {
        self.items.iter().map(|i| i.size).sum()
    }

    pub fn total_out(&self) -> u64 {
        self.items.iter().map(|i| i.est_out).sum()
    }
}

// ======================================================================= memory of what's been done

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Seen {
    size: u64,
    mtime: i64,
    outcome: String, // "done" | "kept"
    #[serde(default)]
    sig: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    files: HashMap<String, Seen>,
}

static INDEX_LOCK: Mutex<()> = Mutex::new(());

/// Where the memory and undo journals live (tests use a scratch folder).
fn data_dir() -> PathBuf {
    if std::env::var_os("FILECONVERTER_CONFIG_DIR").is_some() {
        config_dir()
    } else {
        local_dir()
    }
}

/// Tests keep their files out of the real Recycle Bin.
fn bin_allowed() -> bool {
    std::env::var_os("FILECONVERTER_ARCHIVE_NO_BIN").is_none()
}

fn index_file() -> PathBuf {
    data_dir().join("archive-index.json")
}

fn load_index() -> Index {
    std::fs::read_to_string(index_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_index(ix: &Index) {
    let _g = INDEX_LOCK.lock();
    let _ = std::fs::create_dir_all(data_dir());
    let tmp = data_dir().join("archive-index.tmp");
    if std::fs::write(&tmp, serde_json::to_string(ix).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, index_file());
    }
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

pub(crate) fn mtime(m: &std::fs::Metadata) -> i64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Settings that decide whether a "not worth it" verdict still holds.
fn settings_sig(o: &ArchiveOptions) -> String {
    format!("{}|{}|{}|{}|{}|{}|{}|{}", o.video_quality, o.video_encoder, o.photo_quality, o.min_saving, o.photo_format, o.quality_check, o.audio_format, o.heic_to_jxl)
}

// ======================================================================= scanning

const PHOTO_EXT: &[&str] = &["jpg", "jpeg", "jfif", "jpe"];
const GRAPHIC_EXT: &[&str] = &["png", "bmp", "dib", "tif", "tiff", "tga"];
const AUDIO_EXT: &[&str] = &["wav", "aiff", "aif"];
/// also turned into Opus (lossless sources only; the codec is checked when scanning)
const LOSSLESS_EXT: &[&str] = &["flac", "m4a", "wv", "ape"];
const HEIC_EXT: &[&str] = &["heic", "heif"];
const EFFICIENT_IMG: &[&str] = &["avif", "heic", "heif", "webp", "jxl"];
const EFFICIENT_VIDEO: &[&str] = &["hevc", "av1", "vp9", "vvc"];
const MASTER_VIDEO: &[&str] = &["prores", "dnxhd", "ffv1", "rawvideo", "huffyuv", "utvideo", "cfhd", "v210", "r210", "qtrle"];
const MP4_AUDIO: &[&str] = &["aac", "mp3", "ac3", "eac3", "alac", "flac", "opus"];
const TEXT_SUBS: &[&str] = &["subrip", "mov_text", "ass", "ssa", "webvtt", "text"];

fn skip_dir(name: &str) -> bool {
    name.starts_with('$') || name == ORIGINALS_DIR || name.eq_ignore_ascii_case("System Volume Information")
}

const ATTR_HIDDEN: u32 = 0x2;
const ATTR_SYSTEM: u32 = 0x4;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_RECALL_OPEN: u32 = 0x4_0000;
const ATTR_RECALL_ACCESS: u32 = 0x40_0000;

/// OneDrive online-only and other files whose contents aren't on this PC (reading them downloads them).
pub(crate) fn online_only(m: &std::fs::Metadata) -> bool {
    m.file_attributes() & (ATTR_OFFLINE | ATTR_RECALL_OPEN | ATTR_RECALL_ACCESS) != 0
}

pub(crate) fn walk(dir: &Path, out: &mut Vec<(PathBuf, std::fs::Metadata)>, stop: &AtomicBool) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let attrs = m.file_attributes();
        let name = e.file_name().to_string_lossy().into_owned();
        if m.is_dir() {
            if attrs & (ATTR_REPARSE | ATTR_SYSTEM) == 0 && !skip_dir(&name) {
                walk(&e.path(), out, stop);
            }
        } else if m.is_file() && attrs & (ATTR_HIDDEN | ATTR_SYSTEM) == 0 {
            out.push((e.path(), m));
        }
    }
}

pub(crate) fn is_tmp(p: &Path) -> bool {
    stem(p).ends_with(TMP_TAG)
}

fn rate(s: &str) -> f64 {
    let mut it = s.split('/');
    let a: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let b: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1.0);
    if b > 0.0 {
        a / b
    } else {
        0.0
    }
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// The encoder this run will use for videos.
fn pick_encoder(o: &ArchiveOptions) -> Option<media::Encoder> {
    let all = media::archive_encoders();
    let cpu_av1 = all.iter().find(|e| e.av1 && !e.gpu).cloned();
    if o.video_encoder == "cpu" {
        return cpu_av1.or_else(|| all.iter().find(|e| !e.gpu).cloned());
    }
    all.iter().find(|e| e.av1 && e.gpu).cloned().or(cpu_av1).or_else(|| all.first().cloned())
}

fn quality_q(o: &ArchiveOptions) -> i64 {
    match o.video_quality.as_str() {
        "best" => 28,
        "small" => 36,
        _ => 32,
    }
}

/// VMAF score a new video must reach (95 and up can't be told apart from the original).
fn quality_target(o: &ArchiveOptions) -> f64 {
    #[cfg(test)]
    if let Some(t) = std::env::var("FILECONVERTER_TEST_VMAF_TARGET").ok().and_then(|v| v.parse().ok()) {
        return t;
    }
    match o.video_quality.as_str() {
        "best" => 95.0,
        "small" => 90.0,
        _ => 93.0,
    }
}

/// How many videos are encoded at once. NVIDIA cards run two encodes side by side: measured 1.5x the
/// throughput on an RTX 4080 (decoding on the graphics card too was slower, so the processor decodes).
pub fn video_lanes(enc: Option<&media::Encoder>) -> usize {
    if enc.is_some_and(|e| e.name.ends_with("_nvenc")) {
        2
    } else {
        1
    }
}

/// Throughput gain from the lanes, for the time estimate.
fn lanes_speedup(lanes: usize) -> f64 {
    if lanes >= 2 {
        1.45
    } else {
        1.0
    }
}

/// Time the quality check adds (measured: 1080p30 is scored at ~6x real time, plus ~1 s per pass).
fn vmaf_secs(p: &VideoPlan) -> f64 {
    let scale = (p.width * p.height) as f64 * p.fps.clamp(1.0, 240.0) / (1920.0 * 1080.0 * 30.0);
    media::vmaf_windows(p.duration).iter().map(|(_, len)| 1.0 + if *len > 0.0 { *len } else { p.duration } * 0.17 * scale).sum()
}

/// Rough output size and encode time for a video (measured on an RTX 4080 / Ryzen 7 7800X3D).
fn estimate_video(p: &VideoPlan, size: u64, enc: &media::Encoder, q: i64) -> (u64, f64) {
    let px_rate = (p.width * p.height) as f64 * p.fps.clamp(1.0, 240.0);
    let mut bpp = 0.064 * match q {
        28 => 1.9,
        36 => 0.52,
        _ => 1.0,
    };
    if !enc.gpu {
        bpp *= 0.76;
    }
    if !enc.av1 {
        bpp *= 1.3;
    }
    if p.screen {
        bpp *= 0.3; // measured: a scrolling-text desktop clip came out ~6x smaller with the screen settings
    }
    let audio_bytes: f64 = p.audio.iter().map(|(_, b)| *b as f64).sum::<f64>() * p.duration / 8.0;
    let video_src = (size as f64 - audio_bytes).max(size as f64 * 0.2);
    let video_out = (px_rate * p.duration * bpp / 8.0).min(video_src * 0.6);
    let speed = match (enc.gpu, enc.av1) {
        (true, true) => 540e6,
        (false, true) => 220e6,
        (true, false) => 700e6,
        (false, false) => 60e6,
    };
    ((video_out + audio_bytes) as u64, p.duration * px_rate / speed + 2.0)
}

/// What to do with a probed video, or why it's left alone.
fn plan_video(data: &Value) -> Result<VideoPlan, String> {
    let streams = data.get("streams").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut plan = VideoPlan { duration: num(data.get("format").and_then(|f| f.get("duration"))), vindex: -1, ..Default::default() };
    let mut vcodec = String::new();
    for s in &streams {
        let t = s.get("codec_type").and_then(Value::as_str).unwrap_or("");
        let codec = s.get("codec_name").and_then(Value::as_str).unwrap_or("").to_string();
        let attached = s.get("disposition").and_then(|d| d.get("attached_pic")).and_then(Value::as_i64).unwrap_or(0) != 0;
        match t {
            "video" if !attached && plan.vindex < 0 => {
                plan.vindex = s.get("index").and_then(Value::as_i64).unwrap_or(0);
                plan.width = s.get("width").and_then(Value::as_i64).unwrap_or(0);
                plan.height = s.get("height").and_then(Value::as_i64).unwrap_or(0);
                let avg = rate(s.get("avg_frame_rate").and_then(Value::as_str).unwrap_or(""));
                plan.fps = if avg > 0.0 { avg } else { rate(s.get("r_frame_rate").and_then(Value::as_str).unwrap_or("")) };
                let fo = s.get("field_order").and_then(Value::as_str).unwrap_or("progressive");
                plan.interlaced = matches!(fo, "tt" | "bb" | "tb" | "bt");
                vcodec = codec;
            }
            "audio" => {
                let ch = s.get("channels").and_then(Value::as_i64).unwrap_or(2).max(1) as u64;
                let br = num(s.get("bit_rate")) as u64;
                plan.audio.push((codec, if br > 0 { br } else { ch * 96_000 }));
            }
            "subtitle" => plan.subs.push(codec),
            _ => {}
        }
    }
    if plan.vindex < 0 {
        return Err("no video in it".into());
    }
    if EFFICIENT_VIDEO.contains(&vcodec.as_str()) {
        return Err(format!("already efficient ({})", vcodec.to_uppercase()));
    }
    if MASTER_VIDEO.contains(&vcodec.as_str()) {
        return Err(format!("editing/master format ({}), left alone on purpose", vcodec.to_uppercase()));
    }
    if plan.duration < 1.0 {
        return Err("too short".into());
    }
    if plan.width < 64 || plan.height < 64 {
        return Err("too small".into());
    }
    if plan.fps <= 0.0 {
        plan.fps = 30.0;
    }
    Ok(plan)
}

/// Is this a screen recording (Snipping Tool, Game Bar, OBS, ShadowPlay, ShareX...)? Judged from the name,
/// the folder and the tags the recorder wrote.
pub fn is_screen_recording(path: &Path, data: &Value) -> bool {
    let name = stem(path).to_lowercase();
    if ["screen recording", "screenrecording", "screen_recording", "screencast", "screen capture", "screen-capture", "bandicam", "sharex"].iter().any(|k| name.contains(k)) {
        return true;
    }
    // OBS and Game Bar name files by date and time: "2024-05-01 18-22-07" (Game Bar puts the app name first)
    let tail: String = name.chars().rev().take(19).collect::<Vec<_>>().into_iter().rev().collect();
    let b = tail.as_bytes();
    let stamp = b.len() == 19
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 | 13 | 16 => *c == b'-',
            10 => *c == b' ' || *c == b'_',
            _ => c.is_ascii_digit(),
        });
    let folders: Vec<String> = path.parent().map(|p| p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect()).unwrap_or_default();
    if folders.iter().any(|f| f == "captures" || f == "screen recordings" || f == "obs" || f == "screencasts") {
        return true;
    }
    let tags = format!("{} {}", data.get("format").and_then(|f| f.get("tags")).map(|t| t.to_string()).unwrap_or_default(), data.get("streams").map(|t| t.to_string()).unwrap_or_default()).to_lowercase();
    let recorder = ["obs studio", "obs-studio", "gamedvr", "game bar", "shadowplay", "geforce experience", "nvidia app", "bandicam", "camtasia", "sharex", "snagit", "screen recorder"].iter().any(|k| tags.contains(k));
    recorder || (stamp && matches!(ext_lower(path).as_str(), "mkv" | "mp4" | "flv" | "mov"))
}

/// Pick the output container for a video: keep MKV/WebM, otherwise MP4 unless something can't go in one.
fn video_ext(src: &Path, p: &VideoPlan) -> &'static str {
    let ext = ext_lower(src);
    let image_subs = p.subs.iter().any(|s| !TEXT_SUBS.contains(&s.as_str()));
    match ext.as_str() {
        "mkv" => "mkv",
        "webm" if p.audio.iter().all(|(c, _)| c == "opus" || c == "vorbis") && p.subs.iter().all(|s| s == "webvtt") => "webm",
        _ if image_subs => "mkv",
        "m4v" => "m4v",
        _ => "mp4",
    }
}

#[derive(Clone)]
struct Candidate {
    root: PathBuf,
    path: PathBuf,
    size: u64,
    action: Action,
}

fn classify(path: &Path, size: u64, o: &ArchiveOptions) -> Option<Result<Action, String>> {
    let ext = ext_lower(path);
    let e = ext.as_str();
    let small = |limit: u64, a: Action| if size < limit { Err("small already".to_string()) } else { Ok(a) };
    if PHOTO_EXT.contains(&e) {
        return o.photos.then(|| small(64 * 1024, Action::Photo));
    }
    if GRAPHIC_EXT.contains(&e) {
        return o.graphics.then(|| small(64 * 1024, Action::Graphic));
    }
    if HEIC_EXT.contains(&e) && o.heic_to_jxl {
        return Some(small(64 * 1024, Action::Heic));
    }
    if EFFICIENT_IMG.contains(&e) {
        return (o.photos || o.graphics).then(|| Err(format!("already efficient ({})", e.to_uppercase())));
    }
    if VIDEO_IN.contains(&e) {
        return o.videos.then(|| small(2 * 1024 * 1024, Action::Video));
    }
    if AUDIO_EXT.contains(&e) || (o.audio_format == "opus" && LOSSLESS_EXT.contains(&e)) {
        return o.audio.then(|| small(1024 * 1024, Action::Audio));
    }
    if e == "pdf" {
        return o.pdfs.then(|| small(512 * 1024, Action::Pdf));
    }
    if e == "zip" {
        return o.zips.then(|| small(1024 * 1024, Action::Zip));
    }
    None
}

/// Look through the folders: what can be shrunk, roughly by how much, and how long it will take.
fn scan(o: &ArchiveOptions, state: &Arc<Mutex<State>>, stop: &AtomicBool, notify: &Notify) -> ScanResult {
    let roots: Vec<PathBuf> = o.folders.iter().map(PathBuf::from).filter(|p| p.is_dir()).collect();
    let mut res = ScanResult { roots: roots.clone(), ..Default::default() };
    let ix = load_index();
    let sig = settings_sig(o);
    let mut cands = vec![];
    let mut space: HashMap<PathBuf, FolderSpace> = HashMap::new();
    for root in &roots {
        let mut files = vec![];
        walk(root, &mut files, stop);
        for (path, m) in files {
            if is_tmp(&path) {
                let _ = std::fs::remove_file(&path); // left over from an interrupted run (always ours)
                continue;
            }
            let size = m.len();
            let top = top_folder(root, &path);
            let fs = space.entry(top.clone()).or_insert_with(|| FolderSpace { folder: top, ..Default::default() });
            fs.bytes[space_kind(&path)] += size;
            let Some(verdict) = classify(&path, size, o) else { continue };
            if online_only(&m) {
                res.kept.push(Note { path, size, reason: "online-only (OneDrive): not downloaded".into() });
                continue;
            }
            if let Some(seen) = ix.files.get(&key(&path)) {
                if seen.size == size && seen.mtime == mtime(&m) && (seen.outcome == "done" || seen.sig == sig || seen.sig == "undone") {
                    res.remembered += 1;
                    continue;
                }
            }
            match verdict {
                Ok(action) => cands.push(Candidate { root: root.clone(), path, size, action }),
                Err(reason) => res.kept.push(Note { path, size, reason }),
            }
        }
        if let Ok(mut s) = state.lock() {
            s.scan_seen = cands.len() + res.kept.len() + res.remembered;
        }
        notify();
    }

    let need_probe = cands.iter().any(|c| matches!(c.action, Action::Video | Action::Audio));
    let ffmpeg = media::find_ffmpeg().is_some();
    let has_video = cands.iter().any(|c| c.action == Action::Video);
    let enc = if has_video && ffmpeg { pick_encoder(o) } else { None };
    res.encoder = enc.as_ref().map(|e| e.label.to_string()).unwrap_or_default();
    res.lanes = video_lanes(enc.as_ref());
    res.quality_check = has_video && o.quality_check && ffmpeg && media::has_vmaf();
    res.opts = o.clone();
    // JPEG XL photos need the libjxl tools: fetch them once (about 9 MB, checksum verified)
    let mut jxl_error = None;
    let needs_jxl = cands.iter().any(|c| c.action == Action::Heic || (c.action == Action::Photo && o.photo_format != "avif"));
    if needs_jxl && !jxl::available() {
        if let Ok(mut s) = state.lock() {
            s.scan_note = format!("Downloading the JPEG XL tools (about {} MB, once)…", jxl::DOWNLOAD_MB);
        }
        notify();
        if let Err(e) = jxl::download(&|_, _| {}, stop) {
            jxl_error = Some(format!("JPEG XL tools couldn't be downloaded ({e}); tried again next time"));
        }
        if let Ok(mut s) = state.lock() {
            s.scan_note.clear();
        }
    }
    let ctx = PlanCtx { ffmpeg, enc: enc.clone(), q: quality_q(o), check: res.quality_check, photo_format: o.photo_format.clone(), opus: o.audio_format == "opus", screen: o.screen_mode, jxl_error };
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Result<Item, Note>>> = Mutex::new(vec![]);
    let workers = if need_probe { 6 } else { 1 };
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(c) = cands.get(i) else { break };
                let r = plan_item(c, &ctx);
                if let Ok(mut v) = out.lock() {
                    v.push(r);
                }
                if let Ok(mut s) = state.lock() {
                    s.scan_probed += 1;
                }
                if i.is_multiple_of(25) {
                    notify();
                }
            });
        }
    });
    for r in out.into_inner().unwrap_or_default() {
        match r {
            Ok(item) => res.items.push(item),
            Err(n) => res.kept.push(n),
        }
    }
    // estimates corrected by what earlier runs actually achieved
    let learn = load_learn();
    for it in res.items.iter_mut() {
        if let Some((fo, ft)) = learn.factors(&learn_key(it, o)) {
            it.est_out = ((it.base_out as f64 * fo) as u64).min(it.size);
            it.est_secs = it.base_secs * ft;
            res.learned = true;
        }
    }
    for it in &res.items {
        if let Some(fs) = space.get_mut(&top_folder(&it.root, &it.path)) {
            fs.saving += it.size.saturating_sub(it.est_out);
        }
    }
    let mut space: Vec<FolderSpace> = space.into_values().filter(|f| f.total() > 0).collect();
    space.sort_by(|a, b| b.total().cmp(&a.total()));
    if space.len() > 8 {
        let mut rest = FolderSpace { folder: PathBuf::from("Other folders"), ..Default::default() };
        for f in space.drain(7..) {
            for k in 0..6 {
                rest.bytes[k] += f.bytes[k];
            }
            rest.saving += f.saving;
        }
        space.push(rest);
    }
    res.space = space;
    // biggest wins first; videos are on their own lane, so order within each lane
    res.items.sort_by(|a, b| (b.size - b.est_out.min(b.size)).cmp(&(a.size - a.est_out.min(a.size))));
    let media_secs: f64 = res.items.iter().filter(|i| matches!(i.action, Action::Video | Action::Audio)).map(|i| i.est_secs).sum();
    let other_secs: f64 = res.items.iter().filter(|i| !matches!(i.action, Action::Video | Action::Audio)).map(|i| i.est_secs).sum();
    res.est_secs = (media_secs / lanes_speedup(res.lanes)).max(other_secs / image_workers() as f64);
    res
}

struct PlanCtx {
    ffmpeg: bool,
    enc: Option<media::Encoder>,
    q: i64,
    check: bool,
    photo_format: String,
    opus: bool,
    screen: bool,
    jxl_error: Option<String>,
}

fn plan_item(c: &Candidate, ctx: &PlanCtx) -> Result<Item, Note> {
    let (ffmpeg, enc, q) = (ctx.ffmpeg, ctx.enc.as_ref(), ctx.q);
    let note = |reason: String| Note { path: c.path.clone(), size: c.size, reason };
    let mut item = Item { root: c.root.clone(), path: c.path.clone(), size: c.size, action: c.action, est_out: 0, est_secs: 1.0, video: None, base_out: 0, base_secs: 0.0 };
    match c.action {
        Action::Video => {
            if !ffmpeg {
                return Err(note("needs FFmpeg (convert a video once in the app to download it)".into()));
            }
            let Some(enc) = enc else { return Err(note("FFmpeg has no AV1 or H.265 encoder".into())) };
            let data = media::probe_json(&c.path).map_err(|e| note(media_msg(e)))?;
            let mut plan = plan_video(&data).map_err(note)?;
            plan.ext = video_ext(&c.path, &plan);
            plan.screen = ctx.screen && is_screen_recording(&c.path, &data);
            let (out, secs) = estimate_video(&plan, c.size, enc, q);
            item.est_out = out;
            item.est_secs = secs + if ctx.check { vmaf_secs(&plan) } else { 0.0 };
            item.video = Some(plan);
        }
        Action::Audio => {
            if !ffmpeg {
                return Err(note("needs FFmpeg (convert a video once in the app to download it)".into()));
            }
            let data = media::probe_json(&c.path).map_err(|e| note(media_msg(e)))?;
            let a = data.get("streams").and_then(Value::as_array).and_then(|s| s.iter().find(|x| x.get("codec_type").and_then(Value::as_str) == Some("audio")).cloned());
            let Some(a) = a else { return Err(note("no audio in it".into())) };
            let codec = a.get("codec_name").and_then(Value::as_str).unwrap_or("");
            let lossless = codec.starts_with("pcm_") || matches!(codec, "flac" | "alac" | "wavpack" | "ape");
            if !lossless || (!ctx.opus && !codec.starts_with("pcm_")) {
                return Err(note(format!("already compressed audio ({codec})")));
            }
            if !ctx.opus && codec.contains('f') && (codec.contains("32") || codec.contains("64")) {
                return Err(note("32-bit float audio (FLAC can't hold it exactly)".into()));
            }
            let dur = num(data.get("format").and_then(|f| f.get("duration")));
            let ch = a.get("channels").and_then(Value::as_i64).unwrap_or(2);
            if ctx.opus {
                item.est_out = ((opus_bitrate(ch) as f64 * dur / 8.0) as u64).min(c.size);
                item.est_secs = dur / 60.0 + 0.5;
            } else {
                item.est_out = (c.size as f64 * 0.55) as u64;
                item.est_secs = dur / 150.0 + 0.5;
            }
        }
        Action::Photo => {
            if let Some(e) = &ctx.jxl_error {
                return Err(note(e.clone()));
            }
            let mb = c.size as f64 / 1_048_576.0;
            // measured: a 12 MP / 3 MB photo takes ~2.4 s as AVIF using every core (two run at once,
            // so ~5 s each); JPEG XL takes ~0.6 s for a 2 MB photo (lossless: 23% smaller, q80: 89%)
            (item.est_out, item.est_secs) = match ctx.photo_format.as_str() {
                "jxl_lossless" => ((c.size as f64 * 0.8) as u64, mb * 0.35 + 0.2),
                "jxl" => ((c.size as f64 * 0.3) as u64, mb * 0.3 + 0.2),
                _ => ((c.size as f64 * 0.45) as u64, mb * 1.6 + 0.3),
            };
        }
        Action::Heic => {
            if let Some(e) = &ctx.jxl_error {
                return Err(note(e.clone()));
            }
            item.est_out = (c.size as f64 * 0.85) as u64;
            item.est_secs = c.size as f64 / 1_048_576.0 * 0.6 + 0.4;
        }
        Action::Graphic => {
            let ratio = match ext_lower(&c.path).as_str() {
                "png" => 0.75,
                "bmp" | "dib" | "tga" => 0.3,
                _ => 0.5,
            };
            item.est_out = (c.size as f64 * ratio) as u64;
            item.est_secs = c.size as f64 / 1_048_576.0 * 0.15 + 0.2;
        }
        Action::Pdf => {
            item.est_out = (c.size as f64 * 0.75) as u64;
            item.est_secs = c.size as f64 / 1_048_576.0 * 0.5 + 0.5;
        }
        Action::Zip => {
            let (n, pic, _) = ziparch::inspect(&c.path).map_err(note)?;
            if n == 0 {
                return Err(note("no photos inside to compress".into()));
            }
            let ratio = if ctx.photo_format == "jxl_lossless" { 0.8 } else { 0.45 };
            item.est_out = c.size.saturating_sub((pic as f64 * (1.0 - ratio)) as u64);
            item.est_secs = pic as f64 / 1_048_576.0 * if ctx.photo_format == "avif" { 1.6 } else { 0.4 } + 1.0;
        }
    }
    item.base_out = item.est_out;
    item.base_secs = item.est_secs;
    Ok(item)
}

fn media_msg(e: MediaError) -> String {
    match e {
        MediaError::Failed(s) => s,
        MediaError::Cancelled => "cancelled".into(),
    }
}

/// Pictures encode two at a time; each encode spreads over the picture pool below.
fn image_workers() -> usize {
    2
}

/// Threads for picture encoding, at below-normal priority: the AV1 picture encoder would otherwise take
/// every core at normal priority and starve the (below-normal) FFmpeg doing the videos.
fn image_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("archive-pictures-{i}"))
            .start_handler(|_| winutil::below_normal_thread())
            .build()
            .expect("thread pool")
    })
}

// ======================================================================= converting one file

enum Outcome {
    Replaced { out: PathBuf, before: u64, after: u64, bin: bool, moved_to: Option<PathBuf>, check: Option<Check> },
    Kept(String),
    Failed(String),
    Cancelled,
}

/// Result of the video quality check.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Check {
    pub vmaf: f64,
    /// times it was redone at higher quality to reach the target
    pub redos: u8,
}

fn tmp_path(src: &Path, ext: &str) -> PathBuf {
    src.with_file_name(format!("{}{TMP_TAG}.{ext}", stem(src)))
}

fn pct(new: u64, old: u64) -> i64 {
    if old == 0 {
        0
    } else {
        ((old as f64 - new as f64) / old as f64 * 100.0).round() as i64
    }
}

fn worth_it(new: u64, old: u64, o: &ArchiveOptions) -> bool {
    (new as f64) <= old as f64 * (100 - o.min_saving.clamp(0, 90)) as f64 / 100.0
}

fn not_worth(new: u64, old: u64) -> String {
    let p = pct(new, old);
    if p <= 0 {
        "the compressed version wasn't smaller".into()
    } else {
        format!("only {p}% smaller, not worth replacing")
    }
}

/// The picture filter a video gets (deinterlace, even size); the quality check applies it to the original too.
fn video_filter(p: &VideoPlan) -> String {
    let mut vf = vec![];
    if p.interlaced {
        vf.push("bwdif=mode=send_frame".to_string());
    }
    if p.width % 2 != 0 || p.height % 2 != 0 {
        vf.push("crop=trunc(iw/2)*2:trunc(ih/2)*2".to_string());
    }
    vf.join(",")
}

fn video_args(item: &Item, p: &VideoPlan, enc: &media::Encoder, q: i64) -> Vec<String> {
    // screen recordings: text and still areas hold up at a much higher quantizer (checked by eye and VMAF:
    // a desktop clip kept VMAF 95-96 at +8 while shrinking ~3-6x), and a long keyframe interval helps still content
    let q = if p.screen { q + 8 } else { q };
    let mut a: Vec<String> = vec!["-i".into(), item.path.to_string_lossy().into_owned()];
    a.extend(["-map".into(), format!("0:{}", p.vindex)]);
    let mp4 = matches!(p.ext, "mp4" | "m4v");
    for (i, (codec, _)) in p.audio.iter().enumerate() {
        a.extend(["-map".into(), format!("0:a:{i}")]);
        if mp4 && !MP4_AUDIO.contains(&codec.as_str()) {
            let br = if codec.starts_with("pcm_") || codec == "flac" || codec == "alac" { "256k" } else { "192k" };
            a.extend([format!("-c:a:{i}"), "aac".into(), format!("-b:a:{i}"), br.into()]);
        } else {
            a.extend([format!("-c:a:{i}"), "copy".into()]);
        }
    }
    if !p.subs.is_empty() {
        a.extend(["-map".into(), "0:s?".into(), "-c:s".into(), if mp4 { "mov_text".into() } else { "copy".into() }]);
    }
    a.extend(["-map_metadata".into(), "0".into(), "-map_chapters".into(), "0".into()]);
    let vf = video_filter(p);
    if !vf.is_empty() {
        a.extend(["-vf".into(), vf]);
    }
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match enc.name {
        "av1_nvenc" => {
            a.extend(s(&["-c:v", "av1_nvenc", "-preset", "p6", "-tune", "hq", "-rc", "vbr", "-b:v", "0", "-rc-lookahead", "32", "-spatial-aq", "1", "-pix_fmt", "p010le", "-cq"]));
            a.push(q.to_string());
        }
        "libsvtav1" => {
            a.extend(s(&["-c:v", "libsvtav1", "-preset", "8", "-pix_fmt", "yuv420p10le", "-crf"]));
            a.push(q.to_string());
        }
        "av1_amf" => {
            a.extend(s(&["-c:v", "av1_amf", "-usage", "transcoding", "-quality", "quality", "-rc", "cqp", "-pix_fmt", "p010le"]));
            let qp = (q * 255 / 51).to_string(); // AMF's AV1 scale is 0-255
            a.extend(["-qp_i".into(), qp.clone(), "-qp_p".into(), qp]);
        }
        "av1_qsv" => {
            a.extend(s(&["-c:v", "av1_qsv", "-preset", "slower", "-pix_fmt", "p010le", "-global_quality"]));
            a.push((q * 4).to_string()); // QSV's AV1 ICQ scale is 1-255
        }
        "hevc_nvenc" => {
            a.extend(s(&["-c:v", "hevc_nvenc", "-preset", "p6", "-tune", "hq", "-rc", "vbr", "-b:v", "0", "-spatial-aq", "1", "-pix_fmt", "p010le", "-tag:v", "hvc1", "-cq"]));
            a.push((q - 6).to_string());
        }
        _ => {
            a.extend(s(&["-c:v", "libx265", "-preset", "medium", "-pix_fmt", "yuv420p10le", "-tag:v", "hvc1", "-crf"]));
            a.push((q - 8).to_string());
        }
    }
    if p.screen {
        a.extend(["-g".into(), ((p.fps * 10.0).round() as i64).clamp(30, 1200).to_string()]);
    }
    a.extend(s(&["-fps_mode", "passthrough", "-max_muxing_queue_size", "4096"]));
    if mp4 {
        a.extend(s(&["-movflags", "+faststart+use_metadata_tags"]));
    }
    a
}

/// Check a new video: right codec, same length, all audio tracks, and it decodes to the very end.
fn verify_video(tmp: &Path, p: &VideoPlan) -> Result<(), String> {
    let data = media::probe_json(tmp).map_err(media_msg)?;
    let streams = data.get("streams").and_then(Value::as_array).cloned().unwrap_or_default();
    let v = streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"));
    let codec = v.and_then(|s| s.get("codec_name")).and_then(Value::as_str).unwrap_or("");
    if !matches!(codec, "av1" | "hevc") {
        return Err("the new file has no video".into());
    }
    let audio = streams.iter().filter(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")).count();
    if audio != p.audio.len() {
        return Err(format!("the new file has {audio} audio track(s) instead of {}", p.audio.len()));
    }
    let d = num(data.get("format").and_then(|f| f.get("duration")));
    if (d - p.duration).abs() > (p.duration * 0.01).max(1.0) {
        return Err(format!("the new file is {d:.1}s long instead of {:.1}s", p.duration));
    }
    media::decode_check(tmp, Some(3.0))
}

/// Encode a video, check it, and (with the quality check on) measure it against the original: if it falls
/// short of the target it's redone at higher quality, up to twice.
fn convert_video(item: &Item, o: &ArchiveOptions, ctl: &Control, progress: &dyn Fn(f32)) -> Result<(PathBuf, Option<Check>), Outcome> {
    let p = item.video.as_ref().ok_or_else(|| Outcome::Failed("not probed".into()))?;
    let first = pick_encoder(o).ok_or_else(|| Outcome::Failed("FFmpeg has no AV1 or H.265 encoder".into()))?;
    let mut encoders = vec![first.clone()];
    if first.gpu {
        // if the graphics card refuses (driver, odd size...), the processor can still do it
        if let Some(cpu) = media::archive_encoders().into_iter().find(|e| e.av1 && !e.gpu) {
            encoders.push(cpu);
        }
    }
    let check = o.quality_check && media::has_vmaf();
    let target = quality_target(o);
    let tmp = tmp_path(&item.path, p.ext);
    let mut last = String::new();
    let cancelled = |tmp: &Path| {
        let _ = std::fs::remove_file(tmp);
        Outcome::Cancelled
    };
    'encoders: for enc in encoders {
        let mut q = quality_q(o);
        let mut redos = 0u8;
        loop {
            let args = video_args(item, p, &enc, q);
            match media::run_low(args, &tmp, p.duration, progress, ctl) {
                Err(MediaError::Cancelled) => return Err(cancelled(&tmp)),
                Err(MediaError::Failed(e)) => last = e,
                Ok((true, _)) => match verify_video(&tmp, p) {
                    Ok(()) if !check => return Ok((tmp, None)),
                    Ok(()) => {
                        progress(0.999);
                        match media::vmaf_score(&tmp, &item.path, &video_filter(p), p.duration, ctl) {
                            _ if ctl.cancelled() => return Err(cancelled(&tmp)),
                            // the file itself passed every check; a meter that can't read it doesn't make it bad
                            Err(_) => return Ok((tmp, None)),
                            Ok(v) if v >= target => return Ok((tmp, Some(Check { vmaf: v, redos }))),
                            Ok(_) if redos < 2 => {
                                redos += 1;
                                q -= 4;
                                let _ = std::fs::remove_file(&tmp);
                                progress(0.0);
                                continue;
                            }
                            Ok(v) => {
                                let _ = std::fs::remove_file(&tmp);
                                return Err(Outcome::Kept(format!(
                                    "couldn't reach the quality target even at higher quality (VMAF {v:.1}, target {target:.0}); hard-to-compress video"
                                )));
                            }
                        }
                    }
                    Err(e) => last = format!("check failed: {e}"),
                },
                Ok((false, e)) => last = if e.is_empty() { "FFmpeg failed".into() } else { e },
            }
            let _ = std::fs::remove_file(&tmp);
            progress(0.0);
            continue 'encoders;
        }
    }
    Err(Outcome::Failed(last))
}

/// Opus bit rate: 160 kbit/s for stereo (transparent for almost all music), more for surround.
fn opus_bitrate(channels: i64) -> u64 {
    match channels {
        ..=1 => 96_000,
        2 => 160_000,
        n => (n as u64 * 80_000).min(510_000),
    }
}

/// FFmpeg metadata file escaping.
fn ffmeta_escape(v: &str) -> String {
    let mut o = String::new();
    for c in v.chars() {
        if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(data.len() / 3 * 4 + 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                o.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                o.push('=');
            }
        }
    }
    o
}

/// Tags and cover art for an Opus file. Ogg can't hold a picture stream, so the cover goes in the standard
/// METADATA_BLOCK_PICTURE tag (what players read for Opus/Vorbis covers).
fn opus_metadata(src: &Path, data: &Value) -> Option<PathBuf> {
    let mut lines = vec![";FFMETADATA1".to_string()];
    let mut add_tags = |tags: Option<&Value>| {
        if let Some(t) = tags.and_then(Value::as_object) {
            for (k, v) in t {
                if let Some(v) = v.as_str() {
                    if !k.eq_ignore_ascii_case("encoder") && !lines.iter().any(|l| l.split('=').next().is_some_and(|x| x.eq_ignore_ascii_case(&ffmeta_escape(k)))) {
                        lines.push(format!("{}={}", ffmeta_escape(k), ffmeta_escape(v)));
                    }
                }
            }
        }
    };
    add_tags(data.get("format").and_then(|f| f.get("tags")));
    let streams = data.get("streams").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(a) = streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")) {
        add_tags(a.get("tags"));
    }
    let cover = streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"));
    if let Some(v) = cover {
        let codec = v.get("codec_name").and_then(Value::as_str).unwrap_or("");
        let (ext, mime) = match codec {
            "mjpeg" => ("jpg", "image/jpeg"),
            "png" => ("png", "image/png"),
            _ => ("", ""),
        };
        let idx = v.get("index").and_then(Value::as_i64).unwrap_or(0);
        let pic = std::env::temp_dir().join(format!("fc-cover-{}.{ext}", fastrand::u64(..)));
        if !ext.is_empty() && media::extract_stream(src, idx, &pic).is_ok() {
            if let Ok(img) = std::fs::read(&pic) {
                let (w, h) = (v.get("width").and_then(Value::as_u64).unwrap_or(0) as u32, v.get("height").and_then(Value::as_u64).unwrap_or(0) as u32);
                let mut blk = vec![];
                for n in [3u32, mime.len() as u32] {
                    blk.extend_from_slice(&n.to_be_bytes()); // front cover, mime length
                }
                blk.extend_from_slice(mime.as_bytes());
                for n in [0u32, w, h, 24, 0, img.len() as u32] {
                    blk.extend_from_slice(&n.to_be_bytes()); // no description, size, depth, colours, data length
                }
                blk.extend_from_slice(&img);
                lines.push(format!("METADATA_BLOCK_PICTURE={}", ffmeta_escape(&base64(&blk))));
            }
        }
        let _ = std::fs::remove_file(&pic);
    }
    let path = std::env::temp_dir().join(format!("fc-meta-{}.txt", fastrand::u64(..)));
    std::fs::write(&path, lines.join("\n") + "\n").ok().map(|_| path)
}

fn convert_audio(item: &Item, o: &ArchiveOptions, ctl: &Control, progress: &dyn Fn(f32)) -> Result<PathBuf, Outcome> {
    let data = media::probe_json(&item.path).map_err(|e| Outcome::Failed(media_msg(e)))?;
    let dur = num(data.get("format").and_then(|f| f.get("duration")));
    let opus = o.audio_format == "opus";
    let tmp = tmp_path(&item.path, if opus { "opus" } else { "flac" });
    let src = item.path.to_string_lossy().into_owned();
    let mut meta_file = None;
    let args: Vec<String> = if opus {
        let ch = data
            .get("streams")
            .and_then(Value::as_array)
            .and_then(|s| s.iter().find(|x| x.get("codec_type").and_then(Value::as_str) == Some("audio")).and_then(|a| a.get("channels")).and_then(Value::as_i64))
            .unwrap_or(2);
        meta_file = opus_metadata(&item.path, &data);
        let mut a: Vec<String> = vec!["-i".into(), src];
        if let Some(m) = &meta_file {
            a.extend(["-f".into(), "ffmetadata".into(), "-i".into(), m.to_string_lossy().into_owned(), "-map_metadata".into(), "1".into()]);
        } else {
            a.extend(["-map_metadata".into(), "0".into()]);
        }
        a.extend(["-map".into(), "0:a:0".into(), "-c:a".into(), "libopus".into(), "-b:a".into(), opus_bitrate(ch).to_string(), "-vbr".into(), "on".into()]);
        a
    } else {
        ["-i", &src, "-map", "0:a:0", "-map_metadata", "0", "-c:a", "flac", "-compression_level", "8"].iter().map(|s| s.to_string()).collect()
    };
    let fail = |e: String| {
        let _ = std::fs::remove_file(&tmp);
        Outcome::Failed(e)
    };
    let r = media::run_low(args, &tmp, dur, progress, ctl);
    if let Some(m) = &meta_file {
        let _ = std::fs::remove_file(m);
    }
    match r {
        Err(MediaError::Cancelled) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(Outcome::Cancelled);
        }
        Err(MediaError::Failed(e)) => return Err(fail(e)),
        Ok((false, e)) => return Err(fail(if e.is_empty() { "FFmpeg failed".into() } else { e })),
        Ok((true, _)) => {}
    }
    let out = media::probe_json(&tmp).map_err(|e| fail(media_msg(e)))?;
    let d = num(out.get("format").and_then(|f| f.get("duration")));
    if (d - dur).abs() > 0.5 {
        return Err(fail(format!("check failed: the new file is {d:.1}s long instead of {dur:.1}s")));
    }
    media::decode_check(&tmp, None).map_err(|e| fail(format!("check failed: {e}")))?;
    Ok(tmp)
}

fn convert_pdf(item: &Item) -> Result<PathBuf, Outcome> {
    let opts = PdfOptions { fmt: "compress".into(), dpi: 150, quality: 80, max_px: 3000, bilevel: true };
    let name = format!("{}{TMP_TAG}", stem(&item.path));
    let (out, note) = pdf::compress(&item.path, item.path.parent(), &opts, Some(&name)).map_err(Outcome::Failed)?;
    if out == item.path {
        return Err(Outcome::Kept(if note.contains("password") { "password-protected".into() } else { "already compact".into() }));
    }
    let tmp = tmp_path(&item.path, "pdf");
    if out != tmp {
        let _ = std::fs::remove_file(&tmp);
        if std::fs::rename(&out, &tmp).is_err() {
            let _ = std::fs::remove_file(&out);
            return Err(Outcome::Failed("couldn't save the compressed PDF".into()));
        }
    }
    let (a, b) = (pdf::page_count(&item.path), pdf::page_count(&tmp));
    match (a, b) {
        (Ok(x), Ok(y)) if x == y => Ok(tmp),
        _ => {
            let _ = std::fs::remove_file(&tmp);
            Err(Outcome::Failed("check failed: the compressed PDF didn't have the same pages".into()))
        }
    }
}

/// Move the original out of the way: Recycle Bin when that's safe, otherwise the _Originals folder.
pub(crate) fn dispose(src: &Path, root: &Path, size: u64) -> Result<(bool, Option<PathBuf>), String> {
    if bin_allowed() && winutil::recycle_bin_ok(src, size) && winutil::recycle(&[src.to_path_buf()]) && !src.exists() {
        return Ok((true, None));
    }
    let rel = src.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| PathBuf::from(file_name(src)));
    let dest = unique_path(root.join(ORIGINALS_DIR).join(rel));
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("couldn't make the {ORIGINALS_DIR} folder: {e}"))?;
    }
    std::fs::rename(src, &dest).map_err(|e| format!("couldn't move the original aside: {e}"))?;
    Ok((false, Some(dest)))
}

fn undispose(src: &Path, bin: bool, moved_to: &Option<PathBuf>) {
    if bin {
        winutil::restore_from_recycle_bin(src);
    } else if let Some(m) = moved_to {
        let _ = std::fs::rename(m, src);
    }
}

/// Put the checked new file in place of the original.
fn replace(item: &Item, tmp: &Path) -> Outcome {
    let src = &item.path;
    let ext = tmp.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    winutil::copy_file_dates(src, tmp);
    let after = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    let same = ext_lower(src) == ext;
    let final_path = if same { src.clone() } else { unique_path(src.with_extension(&ext)) };
    if same {
        let (bin, moved_to) = match dispose(src, &item.root, item.size) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(tmp);
                return Outcome::Failed(e);
            }
        };
        if let Err(e) = std::fs::rename(tmp, &final_path) {
            undispose(src, bin, &moved_to);
            let _ = std::fs::remove_file(tmp);
            return Outcome::Failed(format!("couldn't put the new file in place: {e}"));
        }
        return Outcome::Replaced { out: final_path, before: item.size, after, bin, moved_to, check: None };
    }
    if let Err(e) = std::fs::rename(tmp, &final_path) {
        let _ = std::fs::remove_file(tmp);
        return Outcome::Failed(format!("couldn't save the new file: {e}"));
    }
    match dispose(src, &item.root, item.size) {
        Ok((bin, moved_to)) => Outcome::Replaced { out: final_path, before: item.size, after, bin, moved_to, check: None },
        Err(e) => {
            let _ = std::fs::remove_file(&final_path);
            Outcome::Failed(e)
        }
    }
}

fn process(item: &Item, o: &ArchiveOptions, ctl: &Control, progress: &dyn Fn(f32)) -> Outcome {
    let Ok(m) = std::fs::metadata(&item.path) else { return Outcome::Failed("the file is gone".into()) };
    if m.len() != item.size {
        return Outcome::Failed("the file changed since the scan; it'll be checked next time".into());
    }
    if winutil::free_space(&item.path) < item.size + 200 * 1024 * 1024 {
        return Outcome::Failed("not enough free space on the drive to work on it".into());
    }
    let mut check = None;
    let tmp = match item.action {
        Action::Photo if o.photo_format != "avif" => {
            let lossless = o.photo_format == "jxl_lossless";
            match images::jxl_photo_check(&item.path, lossless) {
                Err(ArchiveImageError::Keep(r)) => return Outcome::Kept(r),
                Err(ArchiveImageError::Failed(e)) => return Outcome::Failed(e),
                Ok(()) => {}
            }
            let tmp = tmp_path(&item.path, "jxl");
            let r = if lossless { jxl::encode_lossless(&item.path, &tmp) } else { jxl::encode_lossy(&item.path, &tmp, o.photo_quality) };
            if let Err(e) = r {
                let _ = std::fs::remove_file(&tmp);
                return Outcome::Failed(e);
            }
            tmp
        }
        Action::Photo | Action::Graphic => match images::archive_encode(&item.path, o.photo_quality) {
            Ok((data, ext)) => {
                if !worth_it(data.len() as u64, item.size, o) {
                    return Outcome::Kept(not_worth(data.len() as u64, item.size));
                }
                let tmp = tmp_path(&item.path, ext);
                if let Err(e) = std::fs::write(&tmp, &data) {
                    let _ = std::fs::remove_file(&tmp);
                    return Outcome::Failed(format!("couldn't write the new file: {e}"));
                }
                tmp
            }
            Err(ArchiveImageError::Keep(r)) => return Outcome::Kept(r),
            Err(ArchiveImageError::Failed(e)) => return Outcome::Failed(e),
        },
        Action::Video => match convert_video(item, o, ctl, progress) {
            Ok((t, c)) => {
                check = c;
                t
            }
            Err(out) => return out,
        },
        Action::Heic => {
            let tmp = tmp_path(&item.path, "jxl");
            match heic::to_jxl(&item.path, &tmp, o.photo_quality) {
                Ok(()) => tmp,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return match e {
                        ArchiveImageError::Keep(r) => Outcome::Kept(r),
                        ArchiveImageError::Failed(r) => Outcome::Failed(r),
                    };
                }
            }
        }
        Action::Audio => match convert_audio(item, o, ctl, progress) {
            Ok(t) => t,
            Err(out) => return out,
        },
        Action::Pdf => match convert_pdf(item) {
            Ok(t) => t,
            Err(out) => return out,
        },
        Action::Zip => {
            let tmp = tmp_path(&item.path, "zip");
            match ziparch::recompress(&item.path, &tmp, o, &|| ctl.cancelled()) {
                Ok(_) => tmp,
                Err(_) if ctl.cancelled() => return Outcome::Cancelled,
                Err(ArchiveImageError::Keep(r)) => return Outcome::Kept(r),
                Err(ArchiveImageError::Failed(r)) => return Outcome::Failed(r),
            }
        }
    };
    let after = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(u64::MAX);
    // HEIC -> JPEG XL is about opening the photo anywhere: fine as long as it isn't bigger
    let ok = if item.action == Action::Heic { after <= item.size } else { worth_it(after, item.size, o) };
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Outcome::Kept(if item.action == Action::Heic { "the JPEG XL would be bigger than the HEIC".into() } else { not_worth(after, item.size) });
    }
    if ctl.cancelled() {
        let _ = std::fs::remove_file(&tmp);
        return Outcome::Cancelled;
    }
    let mut out = replace(item, &tmp);
    if let Outcome::Replaced { check: c, .. } = &mut out {
        *c = check;
    }
    out
}

// ======================================================================= learning from past runs

/// What each kind of file was estimated at and actually came to (sums, older runs counting less).
#[derive(Default, Serialize, Deserialize)]
struct Learn {
    kinds: HashMap<String, LearnEntry>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct LearnEntry {
    est_out: f64,
    actual_out: f64,
    est_secs: f64,
    actual_secs: f64,
    files: f64,
}

impl Learn {
    /// (size factor, time factor) once there's enough to go on
    fn factors(&self, key: &str) -> Option<(f64, f64)> {
        let e = self.kinds.get(key)?;
        if e.files < 3.0 || e.est_out <= 0.0 || e.est_secs <= 0.0 {
            return None;
        }
        Some(((e.actual_out / e.est_out).clamp(0.25, 4.0), (e.actual_secs / e.est_secs).clamp(0.25, 4.0)))
    }
}

fn learn_file() -> PathBuf {
    data_dir().join("archive-learn.json")
}

fn load_learn() -> Learn {
    std::fs::read_to_string(learn_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Estimates are learned per kind of file and the settings that matter for it.
fn learn_key(it: &Item, o: &ArchiveOptions) -> String {
    match it.action {
        Action::Video => format!("video|{}|{}|{}", o.video_quality, o.video_encoder, it.video.as_ref().is_some_and(|v| v.screen)),
        Action::Photo => format!("photo|{}|{}", o.photo_format, o.photo_quality),
        Action::Heic => format!("heic|{}", o.photo_quality),
        Action::Graphic => "graphic".into(),
        Action::Audio => format!("audio|{}", o.audio_format),
        Action::Pdf => "pdf".into(),
        Action::Zip => format!("zip|{}", o.photo_format),
    }
}

/// Add a finished run: (key, base estimate, actual size, base seconds, actual seconds) per file.
fn learn_from(results: &[(String, u64, u64, f64, f64)]) {
    if results.is_empty() {
        return;
    }
    let mut l = load_learn();
    let mut touched = std::collections::HashSet::new();
    for (k, est, actual, est_s, actual_s) in results {
        let e = l.kinds.entry(k.clone()).or_default();
        if touched.insert(k.clone()) {
            // older runs count for less, so changes (new drivers, different footage) show through
            for v in [&mut e.est_out, &mut e.actual_out, &mut e.est_secs, &mut e.actual_secs, &mut e.files] {
                *v *= 0.6;
            }
        }
        e.est_out += *est as f64;
        e.actual_out += *actual as f64;
        e.est_secs += est_s;
        e.actual_secs += actual_s;
        e.files += 1.0;
    }
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::write(learn_file(), serde_json::to_string(&l).unwrap_or_default());
}

// ======================================================================= preview (try one file before the run)

/// One file compressed with the current settings, without touching it.
pub struct Preview {
    pub original: image::RgbaImage,
    pub converted: Option<image::RgbaImage>,
    pub before: u64,
    /// size of the new file (videos: projected from the sample)
    pub after: u64,
    pub vmaf: Option<f64>,
    /// left as it is, and why
    pub kept: Option<String>,
    pub note: String,
    /// the encoded video sample, to play
    pub sample: Option<PathBuf>,
}

fn decode_jxl(path: &Path) -> Result<image::RgbaImage, String> {
    let (_, djxl) = jxl::tools().ok_or("the JPEG XL tools aren't installed")?;
    let png = std::env::temp_dir().join(format!("fc-preview-{}.png", fastrand::u64(..)));
    let ok = std::process::Command::new(djxl)
        .arg(path)
        .arg(&png)
        .arg("--quiet")
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let r = if ok { image::open(&png).map(|i| i.to_rgba8()).map_err(|e| e.to_string()) } else { Err("couldn't decode the JPEG XL".into()) };
    let _ = std::fs::remove_file(&png);
    r
}

/// Compress `item` with `o` into a scratch folder and load both versions for comparing side by side.
pub fn preview(item: &Item, o: &ArchiveOptions) -> Result<Preview, String> {
    let before = item.size;
    let mut pv = Preview { original: image::RgbaImage::new(1, 1), converted: None, before, after: 0, vmaf: None, kept: None, note: String::new(), sample: None };
    let scratch = std::env::temp_dir().join("FileConverter preview");
    let _ = std::fs::create_dir_all(&scratch);
    let keep_err = |e: ArchiveImageError, pv: &mut Preview| match e {
        ArchiveImageError::Keep(r) => {
            pv.kept = Some(r);
            Ok(())
        }
        ArchiveImageError::Failed(r) => Err(r),
    };
    match item.action {
        Action::Video => {
            let p = item.video.as_ref().ok_or("not probed")?;
            let len = p.duration.min(6.0);
            let start = if p.duration > 12.0 { (p.duration * 0.4).floor() } else { 0.0 };
            let enc = pick_encoder(o).ok_or("FFmpeg has no AV1 or H.265 encoder")?;
            let out = scratch.join(format!("{} (sample).{}", stem(&item.path), p.ext));
            let mut args = vec!["-ss".to_string(), format!("{start:.3}"), "-t".into(), format!("{len:.3}")];
            args.extend(video_args(item, p, &enc, quality_q(o)));
            match media::run_low(args, &out, len, &|_| {}, &Control::default()) {
                Ok((true, _)) => {}
                Ok((false, e)) | Err(MediaError::Failed(e)) => return Err(if e.is_empty() { "FFmpeg failed".into() } else { e }),
                Err(MediaError::Cancelled) => return Err("cancelled".into()),
            }
            let sample = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            pv.after = (sample as f64 / len.max(0.5) * p.duration) as u64;
            if media::has_vmaf() {
                pv.vmaf = media::vmaf_sample(&out, &item.path, &video_filter(p), start, len).ok();
            }
            let mid = len / 2.0;
            pv.original = media::frame_at(&item.path, start + mid, p.width.clamp(64, 3840) as u32).ok_or("couldn't read a frame of the original")?;
            pv.converted = media::frame_at(&out, mid, p.width.clamp(64, 3840) as u32);
            pv.note = format!("A {len:.0}-second sample from {} on, encoded on your {} at the chosen quality; the full size is projected from it.", duration_text(start), enc.label);
            pv.sample = Some(out);
        }
        Action::Photo | Action::Heic | Action::Graphic => {
            pv.original = images::load_for_display_path(&item.path).or_else(|_| crate::wic::decode(&item.path))?;
            let jxl_out = scratch.join(format!("{}.jxl", stem(&item.path)));
            let use_jxl = item.action == Action::Heic || (item.action == Action::Photo && o.photo_format != "avif");
            if use_jxl {
                if !jxl::available() {
                    jxl::download(&|_, _| {}, &AtomicBool::new(false))?;
                }
                let r = if item.action == Action::Heic {
                    heic::to_jxl(&item.path, &jxl_out, o.photo_quality)
                } else {
                    let lossless = o.photo_format == "jxl_lossless";
                    images::jxl_photo_check(&item.path, lossless).and_then(|_| {
                        if lossless { jxl::encode_lossless(&item.path, &jxl_out) } else { jxl::encode_lossy(&item.path, &jxl_out, o.photo_quality) }.map_err(ArchiveImageError::Failed)
                    })
                };
                match r {
                    Ok(()) => {
                        pv.after = std::fs::metadata(&jxl_out).map(|m| m.len()).unwrap_or(0);
                        pv.converted = Some(decode_jxl(&jxl_out)?);
                        if o.photo_format == "jxl_lossless" && item.action == Action::Photo {
                            pv.note = "Lossless: the same picture, checked to turn back into the identical JPEG.".into();
                        }
                    }
                    Err(e) => keep_err(e, &mut pv)?,
                }
                let _ = std::fs::remove_file(&jxl_out);
            } else {
                match images::archive_encode(&item.path, o.photo_quality) {
                    Ok((data, ext)) => {
                        pv.after = data.len() as u64;
                        pv.converted = Some(images::load_for_display_bytes(&data)?);
                        if ext == "webp" {
                            pv.note = "Lossless: checked to be identical to the original, pixel for pixel.".into();
                        }
                    }
                    Err(e) => keep_err(e, &mut pv)?,
                }
            }
        }
        Action::Audio | Action::Pdf | Action::Zip => return Err("no preview for this kind of file".into()),
    }
    if pv.kept.is_none() && pv.after > 0 {
        let ok = if item.action == Action::Heic { pv.after <= before } else { worth_it(pv.after, before, o) };
        if !ok {
            pv.kept = Some(if item.action == Action::Heic { "the JPEG XL would be bigger than the HEIC".into() } else { not_worth(pv.after, before) });
        }
    }
    Ok(pv)
}

/// Remove preview samples (when the window closes).
pub fn clear_previews() {
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("FileConverter preview"));
}

// ======================================================================= the service (state shared with the window)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Scanning,
    Ready,
    Running,
    Paused,
    Done,
}

#[derive(Clone, Debug)]
pub struct Replaced {
    pub path: PathBuf,
    pub out: PathBuf,
    pub action: Action,
    pub root: PathBuf,
    pub before: u64,
    pub after: u64,
    pub bin: bool,
    pub check: Option<Check>,
    /// what the scan estimated (shown to you) for this file
    pub est_out: u64,
    pub est_secs: f64,
    /// seconds it actually took
    pub secs: f64,
}

#[derive(Clone)]
pub struct State {
    pub phase: Phase,
    pub auto: bool,
    pub auto_paused: bool,
    pub stopped: bool,
    pub scan_seen: usize,
    pub scan_probed: usize,
    /// what the scan is doing besides looking at files (e.g. downloading the JPEG XL tools)
    pub scan_note: String,
    pub scan: Option<ScanResult>,
    pub current: Vec<(PathBuf, f32)>,
    pub done: usize,
    pub total: usize,
    pub est_done: f64,
    pub est_total: f64,
    pub replaced: Vec<Replaced>,
    pub kept: Vec<Note>,
    pub failed: Vec<Note>,
    pub started: Option<Instant>,
    pub finished: Option<chrono::DateTime<chrono::Local>>,
    pub started_at: Option<chrono::DateTime<chrono::Local>>,
    paused_since: Option<Instant>,
    paused_total: Duration,
    finished_elapsed: Duration,
    pub report: Option<PathBuf>,
    pub undo_available: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            auto: false,
            auto_paused: false,
            stopped: false,
            scan_seen: 0,
            scan_probed: 0,
            scan_note: String::new(),
            scan: None,
            current: vec![],
            done: 0,
            total: 0,
            est_done: 0.0,
            est_total: 0.0,
            replaced: vec![],
            kept: vec![],
            failed: vec![],
            started: None,
            finished: None,
            started_at: None,
            paused_since: None,
            paused_total: Duration::ZERO,
            finished_elapsed: Duration::ZERO,
            report: None,
            undo_available: last_journal().is_some(),
        }
    }
}

impl State {
    pub fn saved(&self) -> u64 {
        self.replaced.iter().map(|r| r.before.saturating_sub(r.after)).sum()
    }

    pub fn active(&self) -> Duration {
        let Some(s) = self.started else { return Duration::ZERO };
        let end = match (self.phase, self.paused_since) {
            (_, Some(p)) => p,
            (Phase::Done, _) => s + self.finished_elapsed,
            _ => Instant::now(),
        };
        end.saturating_duration_since(s).saturating_sub(self.paused_total)
    }

    /// Seconds left, from how fast it's actually going compared with the estimate.
    pub fn remaining(&self) -> Option<f64> {
        if self.est_total <= 0.0 {
            return None;
        }
        let left = (self.est_total - self.est_done).max(0.0);
        let active = self.active().as_secs_f64();
        if self.est_done > 5.0 && active > 20.0 {
            Some(active * left / self.est_done)
        } else {
            Some(left)
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Scanning | Phase::Running | Phase::Paused)
    }
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;
/// (title, text, report of a finished run: shows Open report / Undo buttons)
pub type Toast = Arc<dyn Fn(&str, &str, Option<&Path>) + Send + Sync>;

#[derive(Clone)]
pub struct Archive {
    state: Arc<Mutex<State>>,
    /// one per video lane, so Pause/Stop reach every running FFmpeg
    ctls: Arc<Vec<Control>>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    notify: Notify,
    toast: Toast,
}

impl Archive {
    pub fn new(notify: impl Fn() + Send + Sync + 'static, toast: impl Fn(&str, &str, Option<&Path>) + Send + Sync + 'static) -> Self {
        Self {
            state: Default::default(),
            ctls: Arc::new(vec![Control::default(), Control::default()]),
            stop: Default::default(),
            paused: Default::default(),
            notify: Arc::new(notify),
            toast: Arc::new(toast),
        }
    }

    pub fn snapshot(&self) -> State {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn busy(&self) -> bool {
        self.state.lock().map(|s| s.busy()).unwrap_or(false)
    }

    /// Scan the folders; with `then_run`, start straight away (scheduled runs).
    pub fn scan(&self, o: ArchiveOptions, auto: bool, then_run: bool) {
        {
            let Ok(mut s) = self.state.lock() else { return };
            if s.busy() {
                return;
            }
            let undo = s.undo_available;
            *s = State { phase: Phase::Scanning, auto, undo_available: undo, ..Default::default() };
        }
        self.stop.store(false, Ordering::SeqCst);
        let me = self.clone();
        std::thread::spawn(move || {
            winutil::background_thread();
            let res = scan(&o, &me.state, &me.stop, &me.notify);
            let stopped = me.stop.load(Ordering::SeqCst);
            let go = then_run && !stopped && !res.items.is_empty();
            if let Ok(mut s) = me.state.lock() {
                s.phase = if stopped { Phase::Idle } else { Phase::Ready };
                s.scan = Some(res);
            }
            (me.notify)();
            if go {
                me.start(o);
            } else if auto {
                if let Ok(mut s) = me.state.lock() {
                    s.phase = Phase::Idle; // nothing new to do
                }
            }
        });
    }

    /// Compress everything the last scan found.
    pub fn start(&self, o: ArchiveOptions) {
        let items = {
            let Ok(mut s) = self.state.lock() else { return };
            if s.phase != Phase::Ready {
                return;
            }
            let Some(scan) = s.scan.clone() else { return };
            s.phase = Phase::Running;
            s.total = scan.items.len();
            s.est_total = scan.items.iter().map(|i| i.est_secs).sum();
            s.started = Some(Instant::now());
            s.started_at = Some(chrono::Local::now());
            scan.items
        };
        self.stop.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        self.ctls.iter().for_each(Control::reset);
        let me = self.clone();
        std::thread::spawn(move || me.run(items, o));
    }

    pub fn pause(&self, auto: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.phase != Phase::Running {
            return;
        }
        s.phase = Phase::Paused;
        s.auto_paused = auto;
        s.paused_since = Some(Instant::now());
        self.paused.store(true, Ordering::SeqCst);
        self.ctls.iter().for_each(|c| c.suspend(true));
        drop(s);
        (self.notify)();
    }

    pub fn resume(&self) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.phase != Phase::Paused {
            return;
        }
        s.phase = Phase::Running;
        s.auto_paused = false;
        if let Some(p) = s.paused_since.take() {
            s.paused_total += p.elapsed();
        }
        self.paused.store(false, Ordering::SeqCst);
        self.ctls.iter().for_each(|c| c.suspend(false));
        drop(s);
        (self.notify)();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        for c in self.ctls.iter() {
            c.suspend(false);
            c.cancel();
        }
        self.paused.store(false, Ordering::SeqCst);
        if let Ok(mut s) = self.state.lock() {
            s.stopped = true;
            if s.phase == Phase::Ready {
                s.phase = Phase::Idle;
            }
        }
        (self.notify)();
    }

    /// Go back to the start screen after a finished run.
    pub fn reset(&self) {
        if let Ok(mut s) = self.state.lock() {
            if !s.busy() {
                let undo = last_journal().is_some();
                *s = State { undo_available: undo, ..Default::default() };
            }
        }
    }

    fn wait_if_paused(&self) {
        while self.paused.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn run(&self, items: Vec<Item>, o: ArchiveOptions) {
        let run_id = chrono::Local::now().format("%Y-%m-%d %H%M%S").to_string();
        let journal = Arc::new(Mutex::new(Journal { id: run_id.clone(), entries: vec![], kind: "compress".into(), saved: None }));
        let index = Arc::new(Mutex::new(load_index()));
        let sig = settings_sig(&o);
        let (media_items, other): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|i| matches!(i.action, Action::Video | Action::Audio));
        let learned: Mutex<Vec<(String, u64, u64, f64, f64)>> = Mutex::new(vec![]);
        let finish_one = |item: &Item, outcome: Outcome, secs: f64| {
            let mut ix = index.lock().unwrap_or_else(|e| e.into_inner());
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.current.retain(|(p, _)| p != &item.path);
            match outcome {
                Outcome::Cancelled => return,
                Outcome::Replaced { out, before, after, bin, moved_to, check } => {
                    if let Ok(m) = std::fs::metadata(&out) {
                        ix.files.insert(key(&out), Seen { size: m.len(), mtime: mtime(&m), outcome: "done".into(), sig: sig.clone() });
                    }
                    if let Ok(mut j) = journal.lock() {
                        j.entries.push(JournalEntry {
                            original: item.path.to_string_lossy().into_owned(),
                            result: out.to_string_lossy().into_owned(),
                            bin,
                            moved_to: moved_to.map(|m| m.to_string_lossy().into_owned()),
                        });
                        save_journal(&j);
                    }
                    if let Ok(mut l) = learned.lock() {
                        l.push((learn_key(item, &o), item.base_out, after, item.base_secs, secs));
                    }
                    s.replaced.push(Replaced { path: item.path.clone(), out, action: item.action, root: item.root.clone(), before, after, bin, check, est_out: item.est_out, est_secs: item.est_secs, secs });
                }
                Outcome::Kept(reason) => {
                    if let Ok(m) = std::fs::metadata(&item.path) {
                        ix.files.insert(key(&item.path), Seen { size: m.len(), mtime: mtime(&m), outcome: "kept".into(), sig: sig.clone() });
                    }
                    s.kept.push(Note { path: item.path.clone(), size: item.size, reason });
                }
                Outcome::Failed(reason) => s.failed.push(Note { path: item.path.clone(), size: item.size, reason }),
            }
            s.done += 1;
            s.est_done += item.est_secs;
            if s.done.is_multiple_of(20) {
                drop(s);
                save_index(&ix);
            }
        };
        let set_progress = |path: &Path, f: f32| {
            if let Ok(mut s) = self.state.lock() {
                if let Some(c) = s.current.iter_mut().find(|(p, _)| p == path) {
                    c.1 = f;
                }
            }
            (self.notify)();
        };
        let begin = |path: &Path| {
            if let Ok(mut s) = self.state.lock() {
                s.current.push((path.to_path_buf(), 0.0));
            }
            (self.notify)();
        };
        let next = AtomicUsize::new(0);
        let next_media = AtomicUsize::new(0);
        let quiet = Control::default(); // images: Stop is checked between files
        let has_video = media_items.iter().any(|i| i.action == Action::Video);
        let lanes = if has_video { video_lanes(pick_encoder(&o).as_ref()) } else { 1 };
        std::thread::scope(|sc| {
            for ctl in self.ctls.iter().take(lanes.min(media_items.len())) {
                let (me, media_items, next_media, o, begin, set_progress, finish_one) = (self, &media_items, &next_media, &o, &begin, &set_progress, &finish_one);
                sc.spawn(move || {
                    winutil::background_thread();
                    loop {
                        me.wait_if_paused();
                        if me.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let i = next_media.fetch_add(1, Ordering::SeqCst);
                        let Some(item) = media_items.get(i) else { break };
                        begin(&item.path);
                        let path = item.path.clone();
                        let t = Instant::now();
                        let out = process(item, o, ctl, &|f| set_progress(&path, f));
                        finish_one(item, out, t.elapsed().as_secs_f64());
                    }
                });
            }
            for _ in 0..image_workers().min(other.len()) {
                sc.spawn(|| {
                    winutil::background_thread();
                    loop {
                        self.wait_if_paused();
                        if self.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(item) = other.get(i) else { break };
                        begin(&item.path);
                        let t = Instant::now();
                        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| image_pool().install(|| process(item, &o, &quiet, &|_| {}))))
                            .unwrap_or_else(|_| Outcome::Failed("something went wrong while converting this file".into()));
                        finish_one(item, out, t.elapsed().as_secs_f64());
                    }
                });
            }
        });
        save_index(&index.lock().unwrap_or_else(|e| e.into_inner()));
        learn_from(&learned.into_inner().unwrap_or_default());
        let report = {
            let Ok(mut s) = self.state.lock() else { return };
            s.phase = Phase::Done;
            s.current.clear();
            if let Some(p) = s.paused_since.take() {
                s.paused_total += p.elapsed();
            }
            s.finished_elapsed = s.started.map(|t| t.elapsed()).unwrap_or_default();
            s.finished = Some(chrono::Local::now());
            if let Ok(mut j) = journal.lock() {
                if !j.entries.is_empty() {
                    j.saved = Some(s.saved());
                    save_journal(&j);
                }
            }
            s.undo_available = journal.lock().map(|j| !j.entries.is_empty()).unwrap_or(false) || last_journal().is_some();
            let text = report_text(&s);
            let dir = config_dir().join("Archive reports");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(format!("{run_id}.txt"));
            let ok = std::fs::write(&path, text).is_ok();
            s.report = ok.then(|| path.clone());
            (s.auto, s.replaced.len(), s.saved(), s.failed.len(), s.stopped, s.report.clone())
        };
        (self.notify)();
        let (auto, n, saved, failed, stopped, report_path) = report;
        if auto || n > 0 {
            let mut text = if n > 0 {
                format!("Compressed {n} file{} and saved {}.", plural(n), human_size(saved as f64))
            } else {
                "Nothing needed compressing.".to_string()
            };
            if failed > 0 {
                text.push_str(&format!(" {failed} couldn't be done (see the report)."));
            }
            (self.toast)(if stopped { "Archive compression stopped" } else { "Archive compression finished" }, &text, if n > 0 { report_path.as_deref() } else { None });
        }
    }

    /// Runs in the background: starts, pauses and resumes scheduled runs.
    pub fn start_scheduler(&self) {
        let me = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(20));
            let o = Settings::load().archive;
            me.schedule_tick(&o);
        });
    }

    fn schedule_tick(&self, o: &ArchiveOptions) {
        let snap = self.snapshot();
        let hour = chrono::Timelike::hour(&chrono::Local::now()) as i64;
        let now = Conditions { idle_secs: winutil::idle_seconds(), hour, fullscreen: winutil::fullscreen_busy(), scan_due: auto_scan_due() };
        match decide(o, snap.phase, snap.auto, snap.auto_paused, &now) {
            Act::Pause => self.pause(true),
            Act::Resume => self.resume(),
            Act::StopScan => self.stop(),
            Act::Start => {
                mark_auto_scan();
                if snap.phase == Phase::Done {
                    self.reset();
                }
                self.scan(o.clone(), true, true);
            }
            Act::Nothing => {}
        }
    }
}

pub struct Conditions {
    pub idle_secs: u64,
    pub hour: i64,
    pub fullscreen: bool,
    pub scan_due: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Act {
    Nothing,
    Start,
    Pause,
    Resume,
    StopScan,
}

fn in_window(o: &ArchiveOptions, hour: i64) -> bool {
    if !o.window {
        return true;
    }
    let (a, b) = (o.from_hour.rem_euclid(24), o.to_hour.rem_euclid(24));
    if a <= b {
        hour >= a && hour < b
    } else {
        hour >= a || hour < b // e.g. 22:00 to 06:00
    }
}

/// What the schedule should do now. Only runs it started itself are paused or stopped: a run you
/// started by hand is left alone.
pub fn decide(o: &ArchiveOptions, phase: Phase, auto: bool, auto_paused: bool, c: &Conditions) -> Act {
    let window = in_window(o, c.hour);
    let can_run = o.auto && !o.folders.is_empty() && c.idle_secs >= (o.idle_minutes.max(1) as u64) * 60 && window && !c.fullscreen;
    let must_pause = c.idle_secs < 60 || c.fullscreen || !window || !o.auto;
    match phase {
        Phase::Running if auto && must_pause => Act::Pause,
        Phase::Paused if auto_paused && can_run => Act::Resume,
        Phase::Scanning if auto && must_pause => Act::StopScan,
        Phase::Idle | Phase::Done if can_run && c.scan_due => Act::Start,
        _ => Act::Nothing,
    }
}

fn schedule_file() -> PathBuf {
    data_dir().join("archive-last-auto.txt")
}

/// Scheduled scans happen at most every 6 hours.
fn auto_scan_due() -> bool {
    let last = std::fs::read_to_string(schedule_file()).ok().and_then(|t| t.trim().parse::<i64>().ok()).unwrap_or(0);
    chrono::Local::now().timestamp() - last > 6 * 3600
}

fn mark_auto_scan() {
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::write(schedule_file(), chrono::Local::now().timestamp().to_string());
}

// ======================================================================= undo (journal of the last run)

/// One replaced file, or (with an empty `result`) one duplicate that was moved out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct JournalEntry {
    pub original: String,
    pub result: String,
    pub bin: bool,
    pub moved_to: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Journal {
    pub id: String,
    pub entries: Vec<JournalEntry>,
    /// "compress" | "duplicates" | "similar" (older runs: empty, worked out from the entries)
    #[serde(default)]
    pub kind: String,
    /// space saved, once the run has finished
    #[serde(default)]
    pub saved: Option<u64>,
}

fn journal_dir() -> PathBuf {
    data_dir().join("archive-runs")
}

pub(crate) fn save_journal(j: &Journal) {
    let _ = std::fs::create_dir_all(journal_dir());
    let _ = std::fs::write(journal_dir().join(format!("{}.json", j.id)), serde_json::to_string(j).unwrap_or_default());
}

/// The most recent run that replaced files and hasn't been undone.
fn last_journal() -> Option<(PathBuf, Journal)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(journal_dir()).ok()?.flatten().map(|e| e.path()).filter(|p| ext_lower(p) == "json").collect();
    files.sort();
    let p = files.pop()?;
    let j: Journal = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
    (!j.entries.is_empty()).then_some((p, j))
}

/// What "Undo last run" would do: (files, run name, it was a duplicate clean-up).
pub fn undo_summary() -> Option<(usize, String, bool)> {
    last_journal().map(|(_, j)| (j.entries.len(), j.id.clone(), j.entries.iter().all(|e| e.result.is_empty())))
}

/// One past run, for the history list.
#[derive(Clone, Debug)]
pub struct RunInfo {
    pub path: PathBuf,
    pub id: String,
    /// "compress" | "duplicates" | "similar"
    pub kind: String,
    pub files: usize,
    pub saved: Option<u64>,
    /// for older runs whose journal has no total: the figure from the report
    pub saved_text: String,
    pub undone: bool,
    pub report: Option<PathBuf>,
}

impl RunInfo {
    pub fn when(&self) -> String {
        // "2026-11-13 095912 duplicates" -> "2026-11-13 09:59"
        let mut p = self.id.split(' ');
        match (p.next(), p.next()) {
            (Some(d), Some(t)) if t.len() >= 4 => format!("{d} {}:{}", &t[..2], &t[2..4]),
            _ => self.id.clone(),
        }
    }
}

/// Every run that changed files, newest first.
pub fn history() -> Vec<RunInfo> {
    let Ok(rd) = std::fs::read_dir(journal_dir()) else { return vec![] };
    let mut runs: Vec<RunInfo> = rd
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let ext = ext_lower(&p);
            if ext != "json" && ext != "undone" {
                return None;
            }
            let j: Journal = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
            if j.entries.is_empty() {
                return None;
            }
            let kind = if !j.kind.is_empty() {
                j.kind.clone()
            } else if j.entries.iter().all(|e| e.result.is_empty()) {
                "duplicates".into()
            } else {
                "compress".into()
            };
            let report = Some(config_dir().join("Archive reports").join(format!("{}.txt", j.id))).filter(|r| r.is_file());
            let saved_text = match (j.saved, &report) {
                (Some(b), _) => human_size(b as f64),
                (None, Some(r)) => std::fs::read_to_string(r)
                    .ok()
                    .and_then(|t| t.lines().find_map(|l| l.split(", saved ").nth(1).and_then(|x| x.split(" (").next()).map(str::to_string)))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            Some(RunInfo { id: j.id.clone(), kind, files: j.entries.len(), saved: j.saved, saved_text, undone: ext == "undone", report, path: p })
        })
        .collect();
    runs.sort_by(|a, b| b.id.cmp(&a.id));
    runs
}

/// Put the originals of the last run back and move its results to the Recycle Bin.
/// Returns (restored, problems). Undone files are remembered so they aren't compressed again.
pub fn undo_last() -> (usize, Vec<String>) {
    let Some((path, _)) = last_journal() else { return (0, vec!["Nothing to undo.".into()]) };
    undo_run(&path)
}

/// Undo any past run from the history (its journal file).
pub fn undo_run(path: &Path) -> (usize, Vec<String>) {
    let Some(j) = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Journal>(&t).ok()) else {
        return (0, vec!["That run can't be found any more.".into()]);
    };
    if ext_lower(path) != "json" {
        return (0, vec!["That run was already undone.".into()]);
    }
    let mut ix = load_index();
    let (mut restored, mut problems) = (0, vec![]);
    for e in j.entries.iter().rev() {
        let original = PathBuf::from(&e.original);
        let result = PathBuf::from(&e.result);
        let duplicate = e.result.is_empty(); // a removed duplicate: only the original comes back
        if !duplicate {
            let removed = if bin_allowed() { winutil::recycle(std::slice::from_ref(&result)) } else { std::fs::remove_file(&result).is_ok() };
            if result.exists() && !removed {
                problems.push(format!("couldn't remove {}", file_name(&result)));
                continue;
            }
        }
        let back = if original.exists() {
            false
        } else if e.bin {
            winutil::restore_from_recycle_bin(&original)
        } else if let Some(m) = &e.moved_to {
            std::fs::rename(m, &original).is_ok()
        } else {
            false
        };
        if back || original.exists() {
            restored += 1;
            if !duplicate {
                if let Ok(m) = std::fs::metadata(&original) {
                    ix.files.insert(key(&original), Seen { size: m.len(), mtime: mtime(&m), outcome: "kept".into(), sig: "undone".into() });
                }
            }
        } else if duplicate {
            problems.push(format!("couldn't find {} (Recycle Bin emptied?)", file_name(&original)));
        } else {
            problems.push(format!("couldn't find the original of {} (Recycle Bin emptied?)", file_name(&result)));
        }
        if !duplicate {
            ix.files.remove(&key(&result));
        }
    }
    save_index(&ix);
    let _ = std::fs::rename(path, path.with_extension("undone"));
    (restored, problems)
}

// ======================================================================= report

fn fmt_secs(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", (s + 30) / 60)
    } else if s < 86400 {
        format!("{} h {} min", s / 3600, (s % 3600) / 60)
    } else {
        format!("{} days {} h", s / 86400, (s % 86400) / 3600)
    }
}

pub fn duration_text(s: f64) -> String {
    fmt_secs(s)
}

/// Top-level folder under the archive root (for "saved by folder").
fn top_folder(root: &Path, p: &Path) -> PathBuf {
    match p.strip_prefix(root).ok().and_then(|r| r.components().next()) {
        Some(c) if p.parent() != Some(root) => root.join(c.as_os_str()),
        _ => root.to_path_buf(),
    }
}

pub fn by_action(s: &State) -> Vec<(Action, usize, u64, u64)> {
    let mut m: BTreeMap<Action, (usize, u64, u64)> = BTreeMap::new();
    for r in &s.replaced {
        let e = m.entry(r.action).or_default();
        e.0 += 1;
        e.1 += r.before;
        e.2 += r.after;
    }
    m.into_iter().map(|(a, (n, b, c))| (a, n, b, c)).collect()
}

pub fn by_folder(s: &State) -> Vec<(PathBuf, u64)> {
    let mut m: HashMap<PathBuf, u64> = HashMap::new();
    for r in &s.replaced {
        *m.entry(top_folder(&r.root, &r.path)).or_default() += r.before.saturating_sub(r.after);
    }
    let mut v: Vec<(PathBuf, u64)> = m.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// Group notes by reason: (reason, count, bytes).
pub fn reasons(notes: &[Note]) -> Vec<(String, usize, u64)> {
    let mut m: HashMap<String, (usize, u64)> = HashMap::new();
    for n in notes {
        let r = if n.reason.starts_with("only ") && n.reason.ends_with("not worth replacing") { "only a little smaller, not worth replacing".to_string() } else { n.reason.clone() };
        let e = m.entry(r).or_default();
        e.0 += 1;
        e.1 += n.size;
    }
    let mut v: Vec<(String, usize, u64)> = m.into_iter().map(|(r, (n, b))| (r, n, b)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

fn report_text(s: &State) -> String {
    let mut t = vec!["File Converter: archive compression report".to_string(), String::new()];
    if let (Some(a), Some(b)) = (s.started_at, s.finished) {
        t.push(format!("Ran {} to {} ({} of work){}", a.format("%Y-%m-%d %H:%M"), b.format("%H:%M"), fmt_secs(s.active().as_secs_f64()), if s.stopped { ", stopped before the end" } else { "" }));
    }
    if let Some(scan) = &s.scan {
        t.push(format!("Folders: {}", scan.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")));
        if !scan.encoder.is_empty() {
            let lanes = if scan.lanes > 1 { format!(", {} at a time", scan.lanes) } else { String::new() };
            t.push(format!("Videos encoded on: {}{lanes}", scan.encoder));
        }
        let checked: Vec<Check> = s.replaced.iter().filter_map(|r| r.check).collect();
        if !checked.is_empty() {
            let avg = checked.iter().map(|c| c.vmaf).sum::<f64>() / checked.len() as f64;
            let low = checked.iter().map(|c| c.vmaf).fold(f64::MAX, f64::min);
            let redone = checked.iter().filter(|c| c.redos > 0).count();
            t.push(format!(
                "Quality check (VMAF, 100 = identical, 95+ looks the same): average {avg:.1}, lowest {low:.1}{}",
                if redone > 0 { format!("; {redone} video{} redone at higher quality to reach the target", plural(redone)) } else { String::new() }
            ));
        } else if scan.quality_check {
            t.push("Quality check: on".into());
        }
    }
    let before: u64 = s.replaced.iter().map(|r| r.before).sum();
    let after: u64 = s.replaced.iter().map(|r| r.after).sum();
    t.push(String::new());
    t.push(format!(
        "Compressed {} file{}: {} -> {}, saved {} ({}%)",
        s.replaced.len(),
        plural(s.replaced.len()),
        human_size(before as f64),
        human_size(after as f64),
        human_size(s.saved() as f64),
        pct(after, before)
    ));
    let opts = s.scan.as_ref().map(|x| x.opts.clone()).unwrap_or_default();
    for (a, n, b, c) in by_action(s) {
        t.push(format!("  {:<24} {:>6}  {} -> {}  ({}% smaller, now {})", a.label(), n, human_size(b as f64), human_size(c as f64), pct(c, b), a.becomes(&opts)));
    }
    let mut est: BTreeMap<Action, (u64, u64, u64, f64, f64)> = BTreeMap::new();
    for r in &s.replaced {
        let e = est.entry(r.action).or_default();
        e.0 += r.before;
        e.1 += r.est_out;
        e.2 += r.after;
        e.3 += r.est_secs;
        e.4 += r.secs;
    }
    if !est.is_empty() {
        t.push(String::new());
        t.push("Estimated vs actual (the next scan's estimates are adjusted from this):".into());
        for (a, (before, e_out, after, e_secs, secs)) in est {
            let saved_est = before.saturating_sub(e_out);
            let saved = before.saturating_sub(after);
            let off = if saved_est > 0 { (saved as f64 / saved_est as f64 - 1.0) * 100.0 } else { 0.0 };
            t.push(format!(
                "  {:<24} saved {} (estimated {}, {}{:.0}%)   time {} (estimated {})",
                a.label(),
                human_size(saved as f64),
                human_size(saved_est as f64),
                if off >= 0.0 { "+" } else { "" },
                off,
                fmt_secs(secs),
                fmt_secs(e_secs)
            ));
        }
    }
    let screens = s.scan.as_ref().map(|x| x.items.iter().filter(|i| i.video.as_ref().is_some_and(|v| v.screen)).count()).unwrap_or(0);
    if screens > 0 {
        t.push(format!("{screens} screen recording{} encoded with settings for text and still content.", plural(screens)));
    }
    let folders = by_folder(s);
    if folders.len() > 1 {
        t.push(String::new());
        t.push("Saved by folder:".into());
        for (f, b) in folders.iter().take(25) {
            t.push(format!("  {:>10}  {}", human_size(*b as f64), f.display()));
        }
    }
    let binned: Vec<&Replaced> = s.replaced.iter().filter(|r| r.bin).collect();
    let aside = s.replaced.len() - binned.len();
    t.push(String::new());
    if !binned.is_empty() {
        let b: u64 = binned.iter().map(|r| r.before).sum();
        t.push(format!(
            "{} original{} ({}) went to the Recycle Bin. Empty the Bin to get the space back. When the Bin is full, Windows removes its oldest items by itself.",
            binned.len(),
            plural(binned.len()),
            human_size(b as f64)
        ));
    }
    if aside > 0 {
        t.push(format!(
            "{aside} original{} went to “{ORIGINALS_DIR}” folders inside the archive, because their drive has no Recycle Bin (or they're bigger than it). Delete those folders when you're happy.",
            plural(aside)
        ));
    }
    if !s.failed.is_empty() {
        t.push(String::new());
        t.push(format!("Couldn't be done ({}), tried again next time:", s.failed.len()));
        for n in &s.failed {
            t.push(format!("  {}  -  {}", n.path.display(), n.reason));
        }
    }
    let mut kept = s.kept.clone();
    if let Some(scan) = &s.scan {
        kept.extend(scan.kept.iter().cloned());
    }
    if !kept.is_empty() {
        t.push(String::new());
        t.push(format!("Left as they were ({}):", kept.len()));
        for (r, n, b) in reasons(&kept) {
            t.push(format!("  {n:>6}  {r}  ({})", human_size(b as f64)));
        }
        t.push(String::new());
        t.push("Files left as they were:".into());
        for n in &kept {
            t.push(format!("  {}  -  {}", n.path.display(), n.reason));
        }
    }
    if !s.replaced.is_empty() {
        t.push(String::new());
        t.push("Files compressed:".into());
        for r in &s.replaced {
            let q = match r.check {
                Some(c) if c.redos > 0 => format!(", VMAF {:.1}, redone {}x", c.vmaf, c.redos),
                Some(c) => format!(", VMAF {:.1}", c.vmaf),
                None => String::new(),
            };
            t.push(format!("  {}  ->  {}  ({} -> {}{q})", r.path.display(), file_name(&r.out), human_size(r.before as f64), human_size(r.after as f64)));
        }
    }
    t.join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spots_screen_recordings() {
        let none = serde_json::json!({});
        let yes = |p: &str| is_screen_recording(Path::new(p), &none);
        assert!(yes(r"C:\Videos\Screen Recording 2025-03-01 101112.mp4"));
        assert!(yes(r"C:\Videos\Captures\Minecraft 2024-05-01 18-22-07.mp4"));
        assert!(yes(r"D:\Rec\2024-05-01 18-22-07.mkv"));
        assert!(yes(r"D:\Clips\bandicam 2023-01-02.mp4"));
        assert!(!yes(r"D:\Phone\VID_20240501_182207.mp4"));
        assert!(!yes(r"D:\Holiday\beach.mov"));
        let obs = serde_json::json!({"format": {"tags": {"encoder": "OBS Studio (30.1)"}}});
        assert!(is_screen_recording(Path::new(r"D:\x\clip.mp4"), &obs));
    }

    #[test]
    fn learns_from_runs() {
        let mut l = Learn::default();
        assert!(l.factors("photo").is_none());
        l.kinds.insert("photo".into(), LearnEntry { est_out: 100.0, actual_out: 50.0, est_secs: 10.0, actual_secs: 100.0, files: 5.0 });
        let (fo, ft) = l.factors("photo").unwrap();
        assert!((fo - 0.5).abs() < 1e-9);
        assert_eq!(ft, 4.0, "clamped");
        l.kinds.insert("few".into(), LearnEntry { est_out: 1.0, actual_out: 1.0, est_secs: 1.0, actual_secs: 1.0, files: 2.0 });
        assert!(l.factors("few").is_none(), "needs a few files first");
    }

    fn opts() -> ArchiveOptions {
        ArchiveOptions::default()
    }

    #[test]
    fn classifies() {
        let o = opts();
        assert!(matches!(classify(Path::new("a.jpg"), 500_000, &o), Some(Ok(Action::Photo))));
        assert!(matches!(classify(Path::new("a.jpg"), 5_000, &o), Some(Err(_))));
        assert!(matches!(classify(Path::new("a.png"), 500_000, &o), Some(Ok(Action::Graphic))));
        assert!(matches!(classify(Path::new("a.heic"), 500_000, &o), Some(Err(_))));
        assert!(matches!(classify(Path::new("a.mp4"), 50_000_000, &o), Some(Ok(Action::Video))));
        assert!(classify(Path::new("a.txt"), 50_000_000, &o).is_none());
        let off = ArchiveOptions { videos: false, ..opts() };
        assert!(classify(Path::new("a.mp4"), 50_000_000, &off).is_none());
    }

    #[test]
    fn video_plans() {
        let j = serde_json::json!({"format": {"duration": "12.5"}, "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080, "avg_frame_rate": "30000/1001", "field_order": "progressive"},
            {"index": 1, "codec_type": "audio", "codec_name": "pcm_s16le", "channels": 2, "bit_rate": "1536000"}]});
        let p = plan_video(&j).unwrap();
        assert_eq!(p.vindex, 0);
        assert!((p.fps - 29.97).abs() < 0.01);
        assert_eq!(video_ext(Path::new("x.mov"), &p), "mp4");
        let enc = media::Encoder { name: "av1_nvenc", label: "", av1: true, gpu: true };
        let item = Item { root: "C:\\".into(), path: "C:\\x.mov".into(), size: 1, action: Action::Video, est_out: 0, est_secs: 0.0, base_out: 0, base_secs: 0.0, video: None };
        let a = video_args(&item, &VideoPlan { ext: "mp4", ..p.clone() }, &enc, 32);
        assert!(a.windows(2).any(|w| w[0] == "-c:a:0" && w[1] == "aac")); // PCM can't go in MP4
        let hevc = serde_json::json!({"format": {"duration": "12.5"}, "streams": [{"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080}]});
        assert!(plan_video(&hevc).is_err());
    }

    #[test]
    fn savings_rule() {
        let o = opts();
        assert!(worth_it(80, 100, &o));
        assert!(!worth_it(95, 100, &o));
        assert_eq!(not_worth(95, 100), "only 5% smaller, not worth replacing");
    }

    fn ffmpeg(args: &[&str]) {
        let (ff, _) = media::find_ffmpeg().expect("ffmpeg");
        let ok = std::process::Command::new(ff).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status().unwrap().success();
        assert!(ok, "ffmpeg {args:?}");
    }

    fn wait_for(a: &Archive, phases: &[Phase], secs: u64) -> State {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let s = a.snapshot();
            if phases.contains(&s.phase) {
                return s;
            }
            assert!(Instant::now() < end, "timed out in {:?}", s.phase);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Real FFmpeg + GPU: cargo test e2e -- --ignored --nocapture
    /// Screen recording + photos inside ZIPs, end to end, then a second scan that uses what the first run learned.
    #[test]
    #[ignore]
    fn screen_zip_learn() {
        let dir = std::env::temp_dir().join(format!("fc-archive-szl-{}", fastrand::u32(..)));
        let root = dir.join("Archive");
        std::fs::create_dir_all(&root).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        // a "desktop": white page with dark text-like rows, scrolling slowly
        let rec = root.join("Screen Recording 2025-01-01 101010.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "color=c=white:s=1280x720:r=30,drawgrid=w=46:h=20:t=3:c=0x202020,scroll=v=0.0015[bg];testsrc2=s=400x225:r=30[v];[bg][v]overlay=820:440", "-t", "10", "-c:v", "libx264", "-b:v", "10M", "-minrate", "10M", "-maxrate", "10M", "-bufsize", "10M", "-pix_fmt", "yuv420p", &rec.to_string_lossy()]);
        let photo = image::RgbImage::from_fn(2000, 1400, |x, y| {
            let n = (fastrand::u8(..) % 24) as i32 - 12;
            let c = |v: i32| (v + n).clamp(0, 255) as u8;
            image::Rgb([c((x / 9) as i32 % 256), c((y / 6) as i32 % 256), c(((x + y) / 13) as i32 % 256)])
        });
        let mut jpg = vec![];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95).encode_image(&photo).unwrap();
        let make_zip = |path: &Path| {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            for i in 0..2 {
                zw.start_file(format!("pics/photo{i}.jpg"), o).unwrap();
                std::io::Write::write_all(&mut zw, &jpg).unwrap();
            }
            zw.start_file("readme.txt", o).unwrap();
            std::io::Write::write_all(&mut zw, b"holiday").unwrap();
            zw.finish().unwrap();
        };
        for i in 0..3 {
            make_zip(&root.join(format!("holiday{i}.zip")));
        }
        let o = ArchiveOptions { folders: vec![root.to_string_lossy().into_owned()], zips: true, ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o.clone(), false, false);
        let scan = wait_for(&a, &[Phase::Ready], 120).scan.unwrap();
        for i in &scan.items {
            println!("plan   {:?} {} {} -> ~{} screen={:?}", i.action, file_name(&i.path), human_size(i.size as f64), human_size(i.est_out as f64), i.video.as_ref().map(|v| v.screen));
        }
        for n in &scan.kept {
            println!("kept   {}: {} ({})", file_name(&n.path), n.reason, human_size(n.size as f64));
        }
        assert!(!scan.learned);
        assert_eq!(scan.items.iter().filter(|i| i.action == Action::Zip).count(), 3);
        assert!(scan.items.iter().any(|i| i.video.as_ref().is_some_and(|v| v.screen)), "screen recording spotted");
        assert!(scan.space.iter().any(|f| f.bytes[0] > 0 && f.bytes[4] > 0), "space chart has videos and archives");
        a.start(o.clone());
        let s = wait_for(&a, &[Phase::Done], 600);
        for r in &s.replaced {
            println!("done   {} {} -> {} (est {}) {:.1}s {:?}", file_name(&r.out), human_size(r.before as f64), human_size(r.after as f64), human_size(r.est_out as f64), r.secs, r.check);
        }
        for n in s.kept.iter().chain(&s.failed) {
            println!("note   {}: {}", file_name(&n.path), n.reason);
        }
        assert!(s.failed.is_empty());
        assert_eq!(s.replaced.len(), 4);
        let v = s.replaced.iter().find(|r| r.action == Action::Video).unwrap();
        assert!(v.after * 3 < v.before, "screen recording shrank a lot");
        if let Some(c) = v.check {
            assert!(c.vmaf >= 90.0, "{c:?}");
        }
        for r in s.replaced.iter().filter(|r| r.action == Action::Zip) {
            let mut z = zip::ZipArchive::new(std::fs::File::open(&r.out).unwrap()).unwrap();
            assert_eq!(z.len(), 3);
            let names: Vec<String> = (0..3).map(|i| z.by_index(i).unwrap().name().to_string()).collect();
            assert!(names[0].ends_with(".avif") || names[0].ends_with(".jxl"), "{names:?}");
            let mut t = String::new();
            std::io::Read::read_to_string(&mut z.by_name("readme.txt").unwrap(), &mut t).unwrap();
            assert_eq!(t, "holiday");
        }
        let report = std::fs::read_to_string(s.report.as_ref().unwrap()).unwrap();
        assert!(report.contains("Estimated vs actual") && report.contains("screen recording"), "{report}");
        // a second folder of the same kind of ZIPs: estimates now come from the first run
        a.reset();
        let root2 = dir.join("More");
        std::fs::create_dir_all(&root2).unwrap();
        for i in 0..2 {
            make_zip(&root2.join(format!("trip{i}.zip")));
        }
        let o2 = ArchiveOptions { folders: vec![root2.to_string_lossy().into_owned()], zips: true, ..Default::default() };
        a.scan(o2, false, false);
        let scan2 = wait_for(&a, &[Phase::Ready], 120).scan.unwrap();
        assert!(scan2.learned, "learned from the first run");
        let real = s.replaced.iter().find(|r| r.action == Action::Zip).unwrap();
        let est2 = scan2.items[0].est_out;
        println!("zip estimate: first {} -> real {}, now {}", human_size(real.est_out as f64), human_size(real.after as f64), human_size(est2 as f64));
        let off = |e: u64| (e as f64 - real.after as f64).abs();
        assert!(off(est2) <= off(real.est_out) + 1.0, "closer to what really happened");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn e2e() {
        let dir = std::env::temp_dir().join(format!("fc-archive-e2e-{}", fastrand::u32(..)));
        let root = dir.join("Archive");
        std::fs::create_dir_all(root.join("2019")).unwrap();
        std::fs::create_dir_all(root.join("clips")).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        // a photo-like JPEG (smooth gradients + grain), a tiny JPEG, a screenshot-like PNG and BMP
        let photo = image::RgbImage::from_fn(2400, 1600, |x, y| {
            let n = (fastrand::u8(..) % 24) as i32 - 12;
            let c = |v: i32| (v + n).clamp(0, 255) as u8;
            image::Rgb([c((x / 10) as i32 % 256), c((y / 7) as i32 % 256), c(((x + y) / 15) as i32 % 256)])
        });
        let mut jpg = vec![];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95).encode_image(&photo).unwrap();
        std::fs::write(root.join("2019").join("photo.jpg"), &jpg).unwrap();
        image::RgbImage::from_pixel(40, 40, image::Rgb([9, 9, 9])).save(root.join("2019").join("tiny.jpg")).unwrap();
        let shot = image::RgbaImage::from_fn(1400, 900, |x, y| {
            if x > 800 && y > 300 {
                photo.get_pixel(x, y).0.map(|v| v).into_iter().chain([255]).collect::<Vec<u8>>().try_into().map(image::Rgba).unwrap()
            } else if (x / 40 + y / 18) % 7 == 0 {
                image::Rgba([30, 30, 30, 255])
            } else if y < 60 {
                image::Rgba([40, 90, 200, 255])
            } else {
                image::Rgba([250, 250, 250, 255])
            }
        });
        shot.save(root.join("screenshot.png")).unwrap();
        image::DynamicImage::ImageRgba8(shot.clone()).to_rgb8().save(root.join("old.bmp")).unwrap();
        // audio and videos
        let c = root.join("clips");
        let p = |n: &str| c.join(n).to_string_lossy().into_owned();
        ffmpeg(&["-f", "lavfi", "-i", "sine=frequency=440:duration=12", "-ac", "2", "-c:a", "pcm_s16le", &p("tone.wav")]);
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-f", "lavfi", "-i", "sine", "-t", "8", "-c:v", "libx264", "-b:v", "8M", "-c:a", "aac", "-shortest", &p("holiday.mp4")]);
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25", "-f", "lavfi", "-i", "sine", "-t", "6", "-c:v", "libx264", "-b:v", "8M", "-c:a", "pcm_s16le", "-shortest", &p("camera.mov")]);
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-t", "6", "-c:v", "libx265", "-b:v", "4M", &p("phone.mp4")]);

        let o = ArchiveOptions { folders: vec![root.to_string_lossy().into_owned()], ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o.clone(), false, false);
        let s = wait_for(&a, &[Phase::Ready], 120);
        let scan = s.scan.clone().unwrap();
        for i in &scan.items {
            println!("plan   {:?} {} {} -> ~{} in ~{:.1}s", i.action, file_name(&i.path), human_size(i.size as f64), human_size(i.est_out as f64), i.est_secs);
        }
        for n in &scan.kept {
            println!("kept   {}: {}", file_name(&n.path), n.reason);
        }
        println!("encoder: {}  estimate {:.0}s", scan.encoder, scan.est_secs);
        assert_eq!(scan.items.len(), 6, "photo, png, bmp, wav, 2 videos");
        let t = Instant::now();
        a.start(o.clone());
        // both videos should be on the graphics card at the same time (NVIDIA: two lanes)
        let mut most_videos = 0;
        while a.snapshot().phase != Phase::Done {
            let n = a.snapshot().current.iter().filter(|(p, _)| matches!(ext_lower(p).as_str(), "mp4" | "mov")).count();
            most_videos = most_videos.max(n);
            assert!(t.elapsed().as_secs() < 600, "timed out");
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = a.snapshot();
        println!("took {:.1}s, videos at once: {most_videos} (lanes {})", t.elapsed().as_secs_f64(), scan.lanes);
        if scan.lanes == 2 {
            assert_eq!(most_videos, 2, "two videos should encode at once");
        }
        for r in &s.replaced {
            println!("done   {} -> {}  {} -> {}  {:?}", file_name(&r.path), file_name(&r.out), human_size(r.before as f64), human_size(r.after as f64), r.check);
        }
        for n in s.kept.iter().chain(&s.failed) {
            println!("note   {}: {}", file_name(&n.path), n.reason);
        }
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.replaced.len(), 6);
        if media::has_vmaf() {
            for r in s.replaced.iter().filter(|r| r.action == Action::Video) {
                let c = r.check.expect("quality checked");
                assert!(c.vmaf >= 93.0, "{c:?}");
            }
        }
        for f in ["2019/photo.avif", "screenshot.webp", "old.webp", "clips/tone.flac", "clips/holiday.mp4", "clips/camera.mp4"] {
            assert!(root.join(f).exists(), "{f}");
        }
        assert!(!root.join("clips/camera.mov").exists());
        assert!(root.join(ORIGINALS_DIR).join("clips").join("camera.mov").exists());
        let v = media::probe(&root.join("clips/holiday.mp4")).unwrap();
        assert_eq!(v.vcodec.as_deref(), Some("av1"));
        assert_eq!(v.acodec.as_deref(), Some("aac"));
        let cam = media::probe(&root.join("clips/camera.mp4")).unwrap();
        assert_eq!(cam.acodec.as_deref(), Some("aac"), "PCM converted for MP4");
        let webp = image::open(root.join("screenshot.webp")).unwrap().to_rgba8();
        assert_eq!(webp.as_raw(), shot.as_raw(), "lossless");
        println!("{}", std::fs::read_to_string(s.report.clone().unwrap()).unwrap().lines().take(14).collect::<Vec<_>>().join("\n"));

        // second run: everything is remembered
        a.reset();
        a.scan(o.clone(), false, false);
        let s = wait_for(&a, &[Phase::Ready], 60);
        let scan = s.scan.unwrap();
        println!("rescan: {} to do, {} remembered", scan.items.len(), scan.remembered);
        assert_eq!(scan.items.len(), 0);
        assert_eq!(scan.remembered, 5, "avif, 2 webp, 2 mp4 (the flac isn't a candidate at all)");

        // undo puts the originals back
        let (restored, problems) = undo_last();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(restored, 6);
        assert!(root.join("clips/camera.mov").exists() && root.join("2019/photo.jpg").exists() && !root.join("2019/photo.avif").exists());
        let back = media::probe(&root.join("clips/holiday.mp4")).unwrap();
        assert_eq!(back.vcodec.as_deref(), Some("h264"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedule() {
        let o = ArchiveOptions { auto: true, folders: vec!["D:\\A".into()], idle_minutes: 10, ..Default::default() };
        let c = |idle: u64, hour: i64, fs: bool| Conditions { idle_secs: idle, hour, fullscreen: fs, scan_due: true };
        assert_eq!(decide(&o, Phase::Idle, false, false, &c(700, 3, false)), Act::Start);
        assert_eq!(decide(&o, Phase::Idle, false, false, &c(300, 3, false)), Act::Nothing, "not idle long enough");
        assert_eq!(decide(&o, Phase::Idle, false, false, &c(700, 3, true)), Act::Nothing, "game running");
        assert_eq!(decide(&o, Phase::Running, true, false, &c(5, 3, false)), Act::Pause, "you came back");
        assert_eq!(decide(&o, Phase::Running, true, false, &c(900, 3, true)), Act::Pause, "game started");
        assert_eq!(decide(&o, Phase::Running, false, false, &c(5, 3, false)), Act::Nothing, "manual runs aren't paused");
        assert_eq!(decide(&o, Phase::Paused, true, true, &c(700, 3, false)), Act::Resume);
        assert_eq!(decide(&o, Phase::Paused, true, false, &c(700, 3, false)), Act::Nothing, "paused by hand stays paused");
        assert_eq!(decide(&o, Phase::Scanning, true, false, &c(5, 3, false)), Act::StopScan);
        assert_eq!(decide(&o, Phase::Ready, false, false, &c(700, 3, false)), Act::Nothing, "your own scan waits for you");
        let night = ArchiveOptions { window: true, from_hour: 22, to_hour: 6, ..o.clone() };
        assert_eq!(decide(&night, Phase::Idle, false, false, &c(700, 23, false)), Act::Start);
        assert_eq!(decide(&night, Phase::Idle, false, false, &c(700, 2, false)), Act::Start);
        assert_eq!(decide(&night, Phase::Idle, false, false, &c(700, 12, false)), Act::Nothing);
        assert_eq!(decide(&night, Phase::Running, true, false, &c(900, 7, false)), Act::Pause, "window ended");
        let off = ArchiveOptions { auto: false, ..o.clone() };
        assert_eq!(decide(&off, Phase::Idle, false, false, &c(9000, 3, false)), Act::Nothing);
        let not_due = Conditions { scan_due: false, ..c(9000, 3, false) };
        assert_eq!(decide(&o, Phase::Done, false, false, &not_due), Act::Nothing, "at most every 6 hours");
    }

    /// Pause freezes FFmpeg; resume carries on. cargo test --release pause_resume -- --ignored --nocapture
    #[test]
    #[ignore]
    fn pause_resume() {
        let dir = std::env::temp_dir().join(format!("fc-archive-pause-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let v = dir.join("long.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30", "-t", "90", "-vf", "noise=alls=6:allf=t", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "20M", &v.to_string_lossy()]);
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o.clone(), false, true);
        wait_for(&a, &[Phase::Running], 60);
        std::thread::sleep(Duration::from_millis(2500));
        let tmp = tmp_path(&v, "mp4");
        a.pause(false);
        std::thread::sleep(Duration::from_millis(800));
        let s1 = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        std::thread::sleep(Duration::from_millis(2500));
        let s2 = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        println!("paused: {s1} -> {s2} bytes");
        assert!(s1 > 0 && s1 == s2, "FFmpeg kept writing while paused");
        assert_eq!(a.snapshot().phase, Phase::Paused);
        a.resume();
        let s = wait_for(&a, &[Phase::Done], 300);
        assert_eq!(s.replaced.len(), 1, "{:?}", s.failed);
        println!("active {:.1}s (pause not counted)", s.active().as_secs_f64());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Uses the real Recycle Bin (one small file): cargo test --release real_bin -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_bin() {
        let dir = std::env::temp_dir().join(format!("fc-archive-bin-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::remove_var("FILECONVERTER_ARCHIVE_NO_BIN"); // other tests in the same run set it
        let bmp = dir.join("fc-bin-test.bmp");
        image::RgbImage::from_fn(400, 300, |x, y| image::Rgb([x as u8, y as u8, 7])).save(&bmp).unwrap();
        println!("Recycle Bin usable here: {}", winutil::recycle_bin_ok(&bmp, 360_000));
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o, false, true);
        let s = wait_for(&a, &[Phase::Done], 60);
        assert_eq!(s.replaced.len(), 1, "{:?} {:?}", s.failed, s.kept);
        assert!(s.replaced[0].bin, "original should be in the Recycle Bin");
        assert!(!bmp.exists() && dir.join("fc-bin-test.webp").exists());
        let (restored, problems) = undo_last();
        println!("undo: {restored} restored, {problems:?}");
        assert_eq!(restored, 1);
        assert!(bmp.exists() && !dir.join("fc-bin-test.webp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FC_BENCH=path\to.jpg cargo test --release avif_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn avif_bench() {
        let p = PathBuf::from(std::env::var("FC_BENCH").unwrap());
        let t = Instant::now();
        let (data, ext) = images::archive_encode(&p, 80).map_err(|e| format!("{e:?}")).unwrap();
        println!("{} -> {ext} {} in {:.2}s", human_size(std::fs::metadata(&p).unwrap().len() as f64), human_size(data.len() as f64), t.elapsed().as_secs_f64());
    }

    /// Videos below the quality target are redone at higher quality, and kept as they were if even that
    /// isn't enough: cargo test --release quality_retry -- --ignored --nocapture
    #[test]
    #[ignore]
    fn quality_retry() {
        assert!(media::has_vmaf(), "needs an FFmpeg with VMAF");
        let dir = std::env::temp_dir().join(format!("fc-archive-vmaf-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let v = dir.join("noisy.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-t", "8", "-vf", "noise=alls=25:allf=t", "-c:v", "libx264", "-b:v", "25M", &v.to_string_lossy()]);
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], min_saving: 0, ..Default::default() };
        // an impossible target: three encodes (q 32, 28, 24), then the original stays
        std::env::set_var("FILECONVERTER_TEST_VMAF_TARGET", "99.9");
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o.clone(), false, true);
        let s = wait_for(&a, &[Phase::Done], 600);
        println!("kept: {:?}", s.kept);
        assert!(s.replaced.is_empty() && s.kept.len() == 1 && s.kept[0].reason.contains("quality target"), "{:?} {:?}", s.kept, s.failed);
        assert!(v.exists() && !tmp_path(&v, "mp4").exists());
        // a target the first try misses but a redo reaches
        let first = {
            let p = plan_video(&media::probe_json(&v).unwrap()).unwrap();
            let item = Item { root: dir.clone(), path: v.clone(), size: 0, action: Action::Video, est_out: 0, est_secs: 0.0, base_out: 0, base_secs: 0.0, video: Some(VideoPlan { ext: "mp4", ..p.clone() }) };
            let enc = pick_encoder(&o).unwrap();
            let out = dir.join("probe.mp4");
            media::run_low(video_args(&item, item.video.as_ref().unwrap(), &enc, 32), &out, p.duration, &|_| {}, &Control::default()).unwrap();
            let score = media::vmaf_score(&out, &v, "", p.duration, &Control::default()).unwrap();
            let _ = std::fs::remove_file(&out);
            score
        };
        println!("first try scores {first:.2}");
        std::env::set_var("FILECONVERTER_TEST_VMAF_TARGET", format!("{:.2}", first + 0.3));
        let ix = data_dir().join("archive-index.json");
        let _ = std::fs::remove_file(ix); // forget the "kept" verdict
        a.reset();
        a.scan(o, false, true);
        let s = wait_for(&a, &[Phase::Done], 600);
        std::env::remove_var("FILECONVERTER_TEST_VMAF_TARGET");
        assert_eq!(s.replaced.len(), 1, "{:?} {:?}", s.kept, s.failed);
        let c = s.replaced[0].check.unwrap();
        println!("redone: {c:?}");
        assert!(c.redos >= 1 && c.vmaf > first, "{c:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// JPEG XL photos (downloads the libjxl tools once): cargo test --release jxl_photos -- --ignored --nocapture
    #[test]
    #[ignore]
    fn jxl_photos() {
        let dir = std::env::temp_dir().join(format!("fc-archive-jxl-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let photo = image::RgbImage::from_fn(2400, 1600, |x, y| {
            let n = (fastrand::u8(..) % 24) as i32 - 12;
            let c = |v: i32| (v + n).clamp(0, 255) as u8;
            image::Rgb([c((x / 10) as i32 % 256), c((y / 7) as i32 % 256), c(((x + y) / 15) as i32 % 256)])
        });
        let mut jpg = vec![];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95).encode_image(&photo).unwrap();
        let a_path = dir.join("lossless.jpg");
        std::fs::write(&a_path, &jpg).unwrap();
        for (fmt, file) in [("jxl_lossless", "lossless"), ("jxl", "lossy")] {
            if fmt == "jxl" {
                std::fs::write(dir.join("lossy.jpg"), &jpg).unwrap();
            }
            let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], photo_format: fmt.into(), ..Default::default() };
            let a = Archive::new(|| {}, |_, _, _| {});
            let t = Instant::now();
            a.scan(o, false, true);
            let s = wait_for(&a, &[Phase::Done, Phase::Ready], 300);
            assert_eq!(s.phase, Phase::Done, "nothing to do: {:?}", s.scan.map(|x| x.kept));
            let s = wait_for(&a, &[Phase::Done], 300);
            assert!(s.failed.is_empty(), "{:?}", s.failed);
            let r = s.replaced.iter().find(|r| file_name(&r.out) == format!("{file}.jxl")).unwrap_or_else(|| panic!("{:?} {:?}", s.replaced, s.kept));
            println!("{fmt}: {} -> {} in {:.1}s", human_size(r.before as f64), human_size(r.after as f64), t.elapsed().as_secs_f64());
        }
        // the lossless one turns back into the identical JPEG
        let (_, djxl) = jxl::tools().unwrap();
        let back = dir.join("back.jpg");
        assert!(std::process::Command::new(djxl).arg(dir.join("lossless.jxl")).arg(&back).arg("--quiet").status().unwrap().success());
        assert_eq!(std::fs::read(&back).unwrap(), jpg, "bit-exact");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lossless music -> Opus with tags and cover art: cargo test --release opus_music -- --ignored --nocapture
    #[test]
    #[ignore]
    fn opus_music() {
        let dir = std::env::temp_dir().join(format!("fc-archive-opus-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        // noise-like "music" so FLAC can't shrink it much, with a cover and tags
        ffmpeg(&["-f", "lavfi", "-i", "anoisesrc=d=60:c=pink:a=0.3", "-ac", "2", "-c:a", "flac", &p("plain.flac")]);
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=s=400x400:d=1", "-frames:v", "1", &p("cover.jpg")]);
        ffmpeg(&["-i", &p("plain.flac"), "-i", &p("cover.jpg"), "-map", "0", "-map", "1", "-c", "copy", "-disposition:v", "attached_pic", "-metadata", "title=Song Title", "-metadata", "artist=Some Band", &p("song.flac")]);
        std::fs::remove_file(dir.join("plain.flac")).unwrap();
        std::fs::remove_file(dir.join("cover.jpg")).unwrap();
        ffmpeg(&["-f", "lavfi", "-i", "anoisesrc=d=90:a=0.2", "-ac", "2", "-c:a", "aac", "-b:a", "160k", &p("already.m4a")]);
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], audio_format: "opus".into(), ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o, false, true);
        let s = wait_for(&a, &[Phase::Done, Phase::Ready], 120);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        let r = s.replaced.iter().find(|r| file_name(&r.out) == "song.opus").unwrap_or_else(|| panic!("{:?} {:?}", s.replaced, s.scan.as_ref().map(|x| &x.kept)));
        println!("song.flac {} -> song.opus {}", human_size(r.before as f64), human_size(r.after as f64));
        let kept = s.scan.as_ref().unwrap().kept.iter().any(|n| file_name(&n.path) == "already.m4a" && n.reason.contains("already compressed"));
        assert!(kept, "AAC isn't re-encoded");
        let j = media::probe_json(&dir.join("song.opus")).unwrap();
        let streams = j["streams"].as_array().unwrap();
        assert!(streams.iter().any(|x| x["codec_name"] == "opus"));
        assert!(streams.iter().any(|x| x["disposition"]["attached_pic"] == 1), "cover art kept: {j}");
        let text = j.to_string().to_lowercase();
        assert!(text.contains("song title") && text.contains("some band"), "tags kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Preview of a photo and a video: cargo test --release preview_files -- --ignored --nocapture
    #[test]
    #[ignore]
    fn preview_files() {
        let dir = std::env::temp_dir().join(format!("fc-archive-preview-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        let photo = image::RgbImage::from_fn(1600, 1200, |x, y| image::Rgb([(x / 7) as u8, (y / 5) as u8, ((x + y) / 11) as u8]));
        let mut jpg = vec![];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95).encode_image(&photo).unwrap();
        std::fs::write(dir.join("p.jpg"), &jpg).unwrap();
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-t", "20", "-c:v", "libx264", "-b:v", "8M", &dir.join("v.mp4").to_string_lossy()]);
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o.clone(), false, false);
        let s = wait_for(&a, &[Phase::Ready], 120);
        for item in &s.scan.unwrap().items {
            let t = Instant::now();
            let pv = preview(item, &o).unwrap();
            println!("{:?}: {} -> {} vmaf {:?} kept {:?} in {:.1}s", item.action, human_size(pv.before as f64), human_size(pv.after as f64), pv.vmaf, pv.kept, t.elapsed().as_secs_f64());
            assert!(pv.converted.is_some() && pv.after > 0 && pv.after < pv.before);
            assert!(dir.join("p.jpg").exists() && dir.join("v.mp4").exists(), "preview doesn't touch the files");
            if item.action == Action::Video && media::has_vmaf() {
                assert!(pv.vmaf.unwrap() > 80.0);
            }
        }
        clear_previews();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// HEIC -> JPEG XL (HEIC made with Windows' encoder): cargo test --release heic_photos -- --ignored --nocapture
    #[test]
    #[ignore]
    fn heic_photos() {
        let dir = std::env::temp_dir().join(format!("fc-archive-heic-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let img = image::RgbaImage::from_fn(3000, 2000, |x, y| {
            let n = fastrand::u8(..) % 10;
            image::Rgba([((x / 12) as u8).wrapping_add(n), ((y / 8) as u8).wrapping_add(n), (((x + y) / 20) as u8).wrapping_add(n), 255])
        });
        let heic = crate::wic::encode_heic(&img, 90).expect("HEVC extension");
        std::fs::write(dir.join("IMG_0001.HEIC"), &heic).unwrap();
        let o = ArchiveOptions { folders: vec![dir.to_string_lossy().into_owned()], heic_to_jxl: true, photos: false, ..Default::default() };
        let a = Archive::new(|| {}, |_, _, _| {});
        a.scan(o, false, true);
        let s = wait_for(&a, &[Phase::Done], 120);
        println!("replaced {:?}
kept {:?}
failed {:?}", s.replaced.iter().map(|r| (file_name(&r.out), r.before, r.after)).collect::<Vec<_>>(), s.kept, s.failed);
        assert!(s.failed.is_empty());
        if let Some(r) = s.replaced.first() {
            assert_eq!(file_name(&r.out), "IMG_0001.jxl");
            let back = decode_jxl(&r.out).unwrap();
            assert_eq!(back.dimensions(), (3000, 2000));
        } else {
            assert!(s.kept[0].reason.contains("bigger"), "{:?}", s.kept);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_lists_runs() {
        let j = Journal { id: "2026-11-13 095912".into(), entries: vec![], kind: "compress".into(), saved: Some(5) };
        let r = RunInfo { path: PathBuf::new(), id: j.id.clone(), kind: j.kind.clone(), files: 1, saved: j.saved, saved_text: String::new(), undone: false, report: None };
        assert_eq!(r.when(), "2026-11-13 09:59");
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(ffmeta_escape("a=b;c"), "a\\=b\\;c");
        assert_eq!(opus_bitrate(2), 160_000);
    }

    #[test]
    fn hours_wrap() {
        assert_eq!(top_folder(Path::new("D:\\A"), Path::new("D:\\A\\2019\\x.jpg")), PathBuf::from("D:\\A\\2019"));
        assert_eq!(top_folder(Path::new("D:\\A"), Path::new("D:\\A\\x.jpg")), PathBuf::from("D:\\A"));
    }
}
