//! Audio/video conversion via FFmpeg.
//!
//! Video is never re-encoded unless you ask for it: changing format, trimming, rotating and joining
//! all copy the video stream as-is (seconds, zero quality loss). Audio is only converted when the
//! target container can't hold the original audio codec.
//!
//! Things that *do* re-encode, because they can't work otherwise: GIF, audio extraction to
//! MP3/M4A/WAV/FLAC, and the opt-in "compress to under X MB".

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::formats::{ext_lower, file_name, fmt_time, output_path};
#[cfg(windows)]
use crate::net;
use crate::settings::{local_dir, MediaOptions};

pub const NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "macos")]
trait CommandFlags {
    fn creation_flags(&mut self, flags: u32) -> &mut Self;
}

#[cfg(target_os = "macos")]
impl CommandFlags for Command {
    fn creation_flags(&mut self, _: u32) -> &mut Self { self }
}

#[cfg(windows)]
const FFMPEG_EXE: &str = "ffmpeg.exe";
#[cfg(windows)]
const FFPROBE_EXE: &str = "ffprobe.exe";
#[cfg(target_os = "macos")]
const FFMPEG_EXE: &str = "ffmpeg";
#[cfg(target_os = "macos")]
const FFPROBE_EXE: &str = "ffprobe";

#[derive(Debug)]
pub enum MediaError {
    Failed(String),
    Cancelled,
}

impl From<String> for MediaError {
    fn from(s: String) -> Self {
        MediaError::Failed(s)
    }
}

impl From<&str> for MediaError {
    fn from(s: &str) -> Self {
        MediaError::Failed(s.to_string())
    }
}

type Result<T> = std::result::Result<T, MediaError>;

/// Per-file lossless edits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edit {
    pub start: f64,
    pub end: f64,     // 0 = until the end
    pub rotate: i32,  // clockwise degrees: 0, 90, 180, 270
    /// audio tracks to keep, in output order (None = all, as they are; empty = no sound)
    pub tracks: Option<Vec<TrackEdit>>,
}

/// One audio track in the output: which source track (0 = the file's first audio track) and its labels.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TrackEdit {
    pub src: usize,
    /// ISO 639-2 code ("eng"), empty = unknown
    pub language: String,
    pub title: String,
    pub default: bool,
}

/// An audio track as found in a file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioTrack {
    pub codec: String,
    pub channels: i64,
    pub layout: String,
    pub sample_rate: i64,
    pub bitrate: i64,
    pub language: String,
    pub title: String,
    pub default: bool,
}

impl AudioTrack {
    /// "AAC · 5.1 · 48 kHz · 384 kbps"
    pub fn summary(&self) -> String {
        let codec = match self.codec.as_str() {
            "aac" => "AAC".to_string(),
            "ac3" => "Dolby Digital".into(),
            "eac3" => "Dolby Digital+".into(),
            "truehd" => "Dolby TrueHD".into(),
            "dts" => "DTS".into(),
            "opus" => "Opus".into(),
            "mp3" => "MP3".into(),
            "flac" => "FLAC".into(),
            "vorbis" => "Vorbis".into(),
            c if c.starts_with("pcm_") => "PCM".into(),
            c => c.to_uppercase(),
        };
        let ch = match (self.channels, self.layout.as_str()) {
            (_, l) if l.starts_with("5.1") => "5.1".to_string(),
            (_, l) if l.starts_with("7.1") => "7.1".to_string(),
            (1, _) => "mono".into(),
            (2, _) => "stereo".into(),
            (n, _) if n > 0 => format!("{n} ch"),
            _ => String::new(),
        };
        let mut parts = vec![codec];
        if !ch.is_empty() {
            parts.push(ch);
        }
        if self.sample_rate > 0 {
            parts.push(format!("{} kHz", (self.sample_rate as f64 / 1000.0 * 10.0).round() / 10.0));
        }
        if self.bitrate > 0 {
            parts.push(format!("{} kbps", self.bitrate / 1000));
        }
        parts.join(" · ")
    }
}

/// The audio tracks of a file, in order (track i is FFmpeg's 0:a:i).
pub fn audio_tracks(src: &Path) -> Result<Vec<AudioTrack>> {
    let data = probe_json(src)?;
    let mut out = vec![];
    for s in data.get("streams").and_then(Value::as_array).into_iter().flatten() {
        if s.get("codec_type").and_then(Value::as_str) != Some("audio") {
            continue;
        }
        let tag = |k: &str| {
            s.get("tags")
                .and_then(Value::as_object)
                .and_then(|t| t.iter().find(|(name, _)| name.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str().unwrap_or("").to_string()))
                .unwrap_or_default()
        };
        let num = |k: &str| s.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|x| x.parse().ok()))).unwrap_or(0);
        let mut bitrate = num("bit_rate");
        if bitrate == 0 {
            // MKV keeps it in a tag ("BPS")
            bitrate = tag("BPS").parse().unwrap_or(0);
        }
        let mut title = tag("title");
        if title.is_empty() {
            let h = tag("handler_name");
            // MP4 handler names are often just the muxer's default
            if !h.is_empty() && !["soundhandler", "sound handler", "core media audio", "audiohandler"].contains(&h.to_lowercase().as_str()) {
                title = h;
            }
        }
        let lang = tag("language");
        out.push(AudioTrack {
            codec: s.get("codec_name").and_then(Value::as_str).unwrap_or("").to_string(),
            channels: num("channels"),
            layout: s.get("channel_layout").and_then(Value::as_str).unwrap_or("").to_string(),
            sample_rate: num("sample_rate"),
            bitrate,
            language: if lang == "und" { String::new() } else { lang },
            title,
            default: s.get("disposition").and_then(|d| d.get("default")).and_then(Value::as_i64).unwrap_or(0) != 0,
        });
    }
    Ok(out)
}

/// A short sample of one audio track (from `start`, 15 s) as M4A, to listen to it.
pub fn audio_sample(src: &Path, track: usize, start: f64, out: &Path) -> std::result::Result<(), String> {
    let (ffmpeg, _) = find_ffmpeg().ok_or("FFmpeg isn't installed")?;
    let st = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-y", "-ss", &format!("{start:.2}"), "-t", "15", "-i"])
        .arg(src)
        .args(["-map", &format!("0:a:{track}"), "-vn", "-sn", "-c:a", "aac", "-b:a", "192k", "-ac", "2"])
        .arg(out)
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err("couldn't make a sample of this track".into())
    }
}

impl Edit {
    pub fn trimmed(&self) -> bool {
        self.start > 0.0 || self.end > 0.0
    }

    pub fn describe(&self) -> String {
        let mut parts = vec![];
        if self.trimmed() {
            let end = if self.end > 0.0 { fmt_time(self.end) } else { "end".into() };
            parts.push(format!("✂ {}–{}", fmt_time(self.start), end));
        }
        if self.rotate != 0 {
            parts.push(format!("↻ {}°", self.rotate));
        }
        match &self.tracks {
            Some(t) if t.is_empty() => parts.push("🔇 no sound".into()),
            Some(t) => parts.push(format!("♪ {} audio track{} edited", t.len(), if t.len() == 1 { "" } else { "s" })),
            None => {}
        }
        parts.join("  ")
    }
}

/// Cancel flag plus the running FFmpeg process, so Cancel can stop it right away.
#[derive(Clone, Default)]
pub struct Control {
    pub cancel: Arc<AtomicBool>,
    proc: Arc<Mutex<Option<Child>>>,
}

impl Control {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Ok(mut p) = self.proc.lock() {
            if let Some(c) = p.as_mut() {
                let _ = c.kill();
            }
        }
    }

    pub fn reset(&self) {
        self.cancel.store(false, Ordering::Relaxed);
    }

    /// Freeze / unfreeze the running FFmpeg process (archive compression pauses this way).
    #[cfg(windows)]
    pub fn suspend(&self, on: bool) {
        #[link(name = "ntdll")]
        extern "system" {
            fn NtSuspendProcess(h: isize) -> i32;
            fn NtResumeProcess(h: isize) -> i32;
        }
        use std::os::windows::io::AsRawHandle;
        if let Ok(p) = self.proc.lock() {
            if let Some(c) = p.as_ref() {
                let h = c.as_raw_handle() as isize;
                unsafe {
                    if on {
                        NtSuspendProcess(h);
                    } else {
                        NtResumeProcess(h);
                    }
                }
            }
        }
    }
}

pub const CONTAINERS: &[&str] = &["mp4", "mkv", "mov", "webm", "avi"];

/// Video codecs a video can be re-encoded to (FFmpeg's names, as ffprobe reports them).
pub const VIDEO_CODECS: &[(&str, &str)] = &[("copy", "Keep"), ("h264", "H.264"), ("hevc", "H.265"), ("av1", "AV1")];

pub fn codec_label(c: &str) -> &'static str {
    VIDEO_CODECS.iter().find(|(k, _)| *k == c).map(|(_, l)| *l).unwrap_or("video")
}

static CODEC_ENCODERS: Mutex<Vec<(String, Option<&'static str>)>> = Mutex::new(Vec::new());

/// The encoder to use for a codec: the graphics card when it really can (much faster), else the processor.
pub fn codec_encoder(codec: &str) -> Option<&'static str> {
    if let Some(e) = CODEC_ENCODERS.lock().ok().and_then(|g| g.iter().find(|(c, _)| c == codec).map(|(_, e)| *e)) {
        return e;
    }
    let (ffmpeg, _) = tools().ok()?;
    let list = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let candidates: &[&'static str] = match codec {
        "h264" => &["h264_nvenc", "h264_amf", "h264_qsv", "libx264"],
        "hevc" => &["hevc_nvenc", "hevc_amf", "hevc_qsv", "libx265"],
        "av1" => &["av1_nvenc", "av1_amf", "av1_qsv", "libsvtav1", "libaom-av1"],
        _ => &[],
    };
    let gpu = |n: &str| n.ends_with("_nvenc") || n.ends_with("_amf") || n.ends_with("_qsv");
    let found = candidates.iter().copied().find(|n| has_encoder(&list, n) && (!gpu(n) || encoder_works(n)));
    if let Ok(mut g) = CODEC_ENCODERS.lock() {
        g.push((codec.to_string(), found));
    }
    found
}

/// Where an encoder runs, for notes.
pub fn encoder_place(enc: &str) -> &'static str {
    if enc.ends_with("_nvenc") {
        "NVIDIA graphics card"
    } else if enc.ends_with("_amf") {
        "AMD graphics card"
    } else if enc.ends_with("_qsv") {
        "Intel graphics"
    } else {
        "processor"
    }
}

/// FFmpeg arguments to encode the video stream with `enc` at a quality ("best" | "high" | "small").
fn codec_args(enc: &str, codec: &str, quality: &str, ten_bit: bool) -> Vec<String> {
    let step = match quality {
        "best" => 0,
        "small" => 2,
        _ => 1,
    };
    // constant-quality levels per codec, best / high / small (H.264 high ≈ visually lossless in normal viewing)
    let q = match codec {
        "h264" => [18, 21, 25][step],
        "hevc" => [18, 22, 26][step],
        _ => [24, 30, 36][step],
    };
    // H.264 stays 8-bit (10-bit H.264 barely plays anywhere); H.265 and AV1 keep 10-bit sources 10-bit
    let ten = ten_bit && codec != "h264";
    let hw_pix = if ten { "p010le" } else { "yuv420p" };
    let sw_pix = if ten { "yuv420p10le" } else { "yuv420p" };
    let mut a = s(&["-c:v", enc]);
    match enc {
        e if e.ends_with("_nvenc") => {
            a.extend(s(&["-preset", "p6", "-tune", "hq", "-rc", "vbr", "-b:v", "0", "-spatial-aq", "1", "-pix_fmt", hw_pix, "-cq"]));
            a.push((q + 1).to_string());
        }
        e if e.ends_with("_amf") => {
            let qp = if codec == "av1" { q * 255 / 51 } else { q };
            a.extend(s(&["-usage", "transcoding", "-quality", "quality", "-rc", "cqp", "-pix_fmt", hw_pix]));
            a.extend(["-qp_i".into(), qp.to_string(), "-qp_p".into(), qp.to_string()]);
            if codec != "av1" {
                a.extend(["-qp_b".into(), qp.to_string()]);
            }
        }
        e if e.ends_with("_qsv") => {
            a.extend(s(&["-preset", "slower", "-pix_fmt", hw_pix, "-global_quality"]));
            a.push(if codec == "av1" { q * 4 } else { q }.to_string());
        }
        "libx264" => {
            a.extend(s(&["-preset", "medium", "-pix_fmt", "yuv420p", "-crf"]));
            a.push(q.to_string());
        }
        "libx265" => {
            a.extend(s(&["-preset", "medium", "-pix_fmt", sw_pix, "-crf"]));
            a.push(q.to_string());
        }
        "libsvtav1" => {
            a.extend(s(&["-preset", "7", "-pix_fmt", sw_pix, "-crf"]));
            a.push(q.to_string());
        }
        _ => {
            a.extend(s(&["-cpu-used", "6", "-row-mt", "1", "-b:v", "0", "-pix_fmt", sw_pix, "-crf"]));
            a.push(q.to_string());
        }
    }
    if codec == "hevc" {
        a.extend(s(&["-tag:v", "hvc1"])); // so Apple apps, Premiere and Windows recognise it
    }
    a
}

/// Will this file be re-encoded to another codec with these options?
pub fn reencodes(opts: &MediaOptions, info: &Info) -> bool {
    opts.vcodec != "copy" && !opts.vcodec.is_empty() && info.vcodec.as_deref().is_some_and(|c| c != opts.vcodec)
}
pub const ENCODED_AUDIO: &[&str] = &["mp3", "m4a", "wav", "flac", "ogg", "opus"];

fn same_container(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp4" | "m4v" => "mp4",
        "mkv" => "mkv",
        "mov" => "mov",
        "webm" => "webm",
        "avi" => "avi",
        _ => return None,
    })
}

/// Codec of the original audio -> file type for "Original audio" (no re-encode).
fn audio_copy_ext(codec: &str) -> &'static str {
    match codec {
        "aac" | "alac" => "m4a",
        "mp3" => "mp3",
        "opus" => "opus",
        "vorbis" => "ogg",
        "flac" => "flac",
        "ac3" => "ac3",
        "eac3" => "eac3",
        "pcm_s16le" | "pcm_s24le" | "pcm_f32le" => "wav",
        _ => "mka",
    }
}

/// Audio codec to fall back to when a container can't take the original audio.
fn fallback_audio(box_: &str) -> Option<Vec<&'static str>> {
    Some(match box_ {
        "mp4" | "mov" => vec!["-c:a", "aac", "-b:a", "192k"],
        "webm" => vec!["-c:a", "libopus", "-b:a", "160k"],
        "avi" => vec!["-c:a", "libmp3lame", "-b:a", "192k"],
        "mkv" => vec!["-c:a", "flac"],
        _ => return None,
    })
}

/// Audio codecs that common apps reliably play in each container (MKV/MOV take almost anything).
fn well_supported_audio(box_: &str) -> Option<&'static [&'static str]> {
    Some(match box_ {
        "mp4" => &["aac", "mp3", "ac3", "eac3", "alac", "opus", "flac"],
        "avi" => &["mp3", "ac3", "pcm_s16le", "aac"],
        "webm" => &["opus", "vorbis"],
        _ => return None,
    })
}

// ---------------------------------------------------------------- locating ffmpeg

pub fn app_ffmpeg_dir() -> PathBuf {
    local_dir().join("ffmpeg")
}

#[cfg(windows)]
const FFMPEG_RELEASES_API: &str = "https://api.github.com/repos/GyanD/codexffmpeg/releases/latest";
#[cfg(windows)]
const FFMPEG_FALLBACK_URL: &str = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";

static FFMPEG_CACHE: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

#[cfg(windows)]
fn which(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?.to_str()?.split(';').map(|d| Path::new(d.trim_matches('"')).join(exe)).find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn which(exe: &str) -> impl Iterator<Item = PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe))
        .filter(|file| file.is_file())
        .collect::<Vec<_>>()
        .into_iter()
}

/// (ffmpeg, ffprobe) paths, or None if FFmpeg isn't installed.
pub fn find_ffmpeg() -> Option<(PathBuf, PathBuf)> {
    if let Ok(c) = FFMPEG_CACHE.lock() {
        if let Some((a, b)) = c.as_ref() {
            if a.exists() && b.exists() {
                return Some((a.clone(), b.clone()));
            }
        }
    }
    let app_only = std::env::var("FILECONVERTER_IGNORE_SYSTEM_FFMPEG").as_deref() == Ok("1");
    let mut candidates = vec![app_ffmpeg_dir().join("bin").join(FFMPEG_EXE)];
    if !app_only {
        candidates.extend(which(FFMPEG_EXE));
        #[cfg(target_os = "macos")]
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
            candidates.push(Path::new(dir).join(FFMPEG_EXE));
        }
        #[cfg(windows)]
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let pk = PathBuf::from(local).join("Microsoft").join("WinGet").join("Packages");
            if let Ok(rd) = std::fs::read_dir(&pk) {
                for d in rd.flatten() {
                    if d.file_name().to_string_lossy().to_lowercase().contains("ffmpeg") {
                        if let Ok(sub) = std::fs::read_dir(d.path()) {
                            candidates.extend(sub.flatten().map(|s| s.path().join("bin").join("ffmpeg.exe")));
                        }
                    }
                }
            }
        }
        #[cfg(windows)]
        candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
        #[cfg(windows)]
        candidates.push(PathBuf::from(r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"));
    }
    for ff in candidates {
        let probe = ff.with_file_name(FFPROBE_EXE);
        if ff.is_file() && probe.is_file() {
            if let Ok(mut c) = FFMPEG_CACHE.lock() {
                *c = Some((ff.clone(), probe.clone()));
            }
            return Some((ff, probe));
        }
    }
    None
}

/// (download URL, size in bytes or 0, expected sha256) for the official 'essentials' Windows build.
#[cfg(windows)]
fn ffmpeg_source() -> std::result::Result<(String, u64, String), String> {
    if let Ok(rel) = net::get_json(FFMPEG_RELEASES_API) {
        for a in rel.get("assets").and_then(Value::as_array).into_iter().flatten() {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            let digest = a.get("digest").and_then(Value::as_str).unwrap_or("");
            if name.ends_with("essentials_build.zip") && digest.starts_with("sha256:") {
                let url = a.get("browser_download_url").and_then(Value::as_str).unwrap_or("").to_string();
                let size = a.get("size").and_then(Value::as_u64).unwrap_or(0);
                return Ok((url, size, digest[7..].to_lowercase()));
            }
        }
    }
    let sha = net::get_text(&format!("{FFMPEG_FALLBACK_URL}.sha256"))?;
    Ok((FFMPEG_FALLBACK_URL.into(), 0, sha.split_whitespace().next().unwrap_or("").to_lowercase()))
}

/// Download FFmpeg into the app's own folder (no admin, no winget). Verifies the SHA-256 checksum.
#[cfg(windows)]
pub fn download_ffmpeg(progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<()> {
    let (url, size, expected) = ffmpeg_source()?;
    let dir = app_ffmpeg_dir();
    let parent = dir.parent().unwrap_or(Path::new(".")).to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let tmp_zip = parent.join("ffmpeg-download.zip");
    let result = (|| -> Result<()> {
        let sha = match net::download(&url, &tmp_zip, size, progress, cancel) {
            Ok(s) => s,
            Err(Ok(net::Cancelled)) => return Err(MediaError::Cancelled),
            Err(Err(e)) => return Err(e.into()),
        };
        if sha != expected {
            return Err("The FFmpeg download was damaged (checksum mismatch). Please try again.".into());
        }
        let staging = parent.join("ffmpeg-new");
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(staging.join("bin")).map_err(|e| e.to_string())?;
        let f = std::fs::File::open(&tmp_zip).map_err(|e| e.to_string())?;
        let mut z = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
        for i in 0..z.len() {
            let mut entry = z.by_index(i).map_err(|e| e.to_string())?;
            let full = entry.name().to_string();
            let name = full.rsplit('/').next().unwrap_or("").to_string();
            let target = if (name == "ffmpeg.exe" || name == "ffprobe.exe") && full.contains("/bin/") {
                staging.join("bin").join(&name)
            } else if (name == "LICENSE" || name == "README.txt") && full.matches('/').count() == 1 {
                staging.join(&name) // FFmpeg is GPL: keep its licence and source link
            } else {
                continue;
            };
            let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        }
        if !staging.join("bin").join("ffprobe.exe").exists() {
            return Err("The FFmpeg download didn't contain the expected files.".into());
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&staging, &dir).map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&tmp_zip);
    result?;
    if let Ok(mut c) = FFMPEG_CACHE.lock() {
        *c = None;
    }
    find_ffmpeg().map(|_| ()).ok_or_else(|| "FFmpeg was downloaded but couldn't be found.".into())
}

#[cfg(windows)]
pub fn install_ffmpeg_command() -> Vec<&'static str> {
    vec!["winget", "install", "-e", "--id", "Gyan.FFmpeg", "--accept-source-agreements", "--accept-package-agreements"]
}

// ---------------------------------------------------------------- probing

#[derive(Clone, Debug, Default)]
pub struct Info {
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub vcodec: Option<String>,
    /// codec of every audio track, in order
    pub acodecs: Vec<String>,
    /// pixel format of the video, e.g. yuv420p10le
    pub pix_fmt: String,
    pub acodec: Option<String>,
    pub subs: bool,
    pub rotation: i64, // display rotation, degrees counter-clockwise
}

fn tools() -> Result<(PathBuf, PathBuf)> {
    #[cfg(windows)]
    let message = "FFmpeg isn't installed. Use Settings → Download FFmpeg.";
    #[cfg(target_os = "macos")]
    let message = "FFmpeg and FFprobe are required for audio and video. Run brew install ffmpeg in Terminal.";
    find_ffmpeg().ok_or_else(|| message.into())
}

/// ffprobe's full JSON description (format + streams) of a file.
pub fn probe_json(src: &Path) -> Result<Value> {
    let (_, ffprobe) = tools()?;
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(src)
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        let tail: String = err.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("Can't read this file: {}", if tail.is_empty() { "unknown format".into() } else { tail }).into());
    }
    Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
}

pub fn probe(src: &Path) -> Result<Info> {
    let data = probe_json(src)?;
    let mut info = Info::default();
    let fmt = data.get("format");
    info.duration = fmt.and_then(|f| f.get("duration")).and_then(Value::as_str).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    for s in data.get("streams").and_then(Value::as_array).into_iter().flatten() {
        let t = s.get("codec_type").and_then(Value::as_str).unwrap_or("");
        let codec = s.get("codec_name").and_then(Value::as_str).map(str::to_string);
        let attached = s.get("disposition").and_then(|d| d.get("attached_pic")).and_then(Value::as_i64).unwrap_or(0) != 0;
        if t == "video" && !attached && info.vcodec.is_none() {
            info.vcodec = codec;
            info.pix_fmt = s.get("pix_fmt").and_then(Value::as_str).unwrap_or("").to_string();
            info.width = s.get("width").and_then(Value::as_i64).unwrap_or(0);
            info.height = s.get("height").and_then(Value::as_i64).unwrap_or(0);
            info.rotation = rotation(s);
            if info.rotation.abs() % 180 == 90 {
                std::mem::swap(&mut info.width, &mut info.height); // phone videos: report display size
            }
        } else if t == "audio" {
            info.acodecs.push(codec.clone().unwrap_or_default());
            if info.acodec.is_none() {
                info.acodec = codec;
            }
        } else if t == "subtitle" {
            info.subs = true;
        }
    }
    Ok(info)
}

fn rotation(stream: &Value) -> i64 {
    for sd in stream.get("side_data_list").and_then(Value::as_array).into_iter().flatten() {
        if let Some(r) = sd.get("rotation") {
            if let Some(v) = r.as_f64() {
                return v.round() as i64;
            }
        }
    }
    // old-style tag is clockwise
    stream.get("tags").and_then(|t| t.get("rotate")).and_then(Value::as_str).and_then(|s| s.parse::<i64>().ok()).map(|v| -v).unwrap_or(0)
}

// ---------------------------------------------------------------- command building

fn target_ext(src: &Path, fmt: &str, info: &Info) -> String {
    match fmt {
        "audio" => audio_copy_ext(info.acodec.as_deref().unwrap_or("")).to_string(),
        "same" => ext_lower(src),
        f => f.to_string(),
    }
}

fn container(src: &Path, fmt: &str) -> String {
    if fmt == "same" {
        same_container(&ext_lower(src)).unwrap_or("other").to_string()
    } else {
        fmt.to_string()
    }
}

const LOUDNORM: &[&str] = &["-af", "loudnorm=I=-16:TP=-1.5:LRA=11", "-ar", "48000"];

fn encode_audio(target: &str, br: i64) -> Vec<String> {
    let v: Vec<String> = match target {
        "mp3" => vec!["-c:a".into(), "libmp3lame".into(), "-b:a".into(), format!("{br}k")],
        "m4a" => vec!["-c:a".into(), "aac".into(), "-b:a".into(), format!("{br}k")],
        "wav" => vec!["-c:a".into(), "pcm_s16le".into()],
        "flac" => vec!["-c:a".into(), "flac".into(), "-compression_level".into(), "8".into()],
        "ogg" => vec!["-c:a".into(), "libvorbis".into(), "-b:a".into(), format!("{br}k")],
        _ => vec!["-c:a".into(), "libopus".into(), "-b:a".into(), format!("{}k", br.min(256))],
    };
    v
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Options placed before -i: seeking and rotation metadata.
fn input_args(src: &Path, edit: &Edit, info: &Info, lossless_rotate: bool) -> Vec<String> {
    let mut pre = vec![];
    if edit.start > 0.0 {
        pre.extend(["-ss".to_string(), format!("{:.3}", edit.start)]);
    }
    if edit.rotate != 0 && lossless_rotate {
        let ccw = info.rotation - edit.rotate as i64;
        let ccw = (ccw + 180).rem_euclid(360) - 180;
        pre.extend(["-display_rotation:v:0".to_string(), ccw.to_string()]);
    }
    pre.extend(["-i".to_string(), src.to_string_lossy().into_owned()]);
    pre
}

fn duration_args(edit: &Edit) -> Vec<String> {
    if edit.end > 0.0 {
        vec!["-t".into(), format!("{:.3}", (edit.end - edit.start).max(0.05))]
    } else {
        vec![]
    }
}

fn clip_duration(info: &Info, edit: &Edit) -> f64 {
    let end = if edit.end > 0.0 { edit.end } else { info.duration };
    (end - edit.start).max(0.0)
}

#[cfg(test)]
fn build_attempts(src: &Path, fmt: &str, opts: &MediaOptions, info: &Info) -> Result<Vec<(Vec<String>, String)>> {
    build_attempts_with(src, fmt, opts, info, &Edit::default())
}

/// This file's edit with the all-videos track choice filled in when it fits (same number of audio tracks and
/// no choice of its own). Also a note for files it couldn't apply to.
pub fn shared_tracks(edit: &Edit, opts: &MediaOptions, info: &Info) -> (Edit, String) {
    let mut e = edit.clone();
    let Some(t) = &opts.tracks else { return (e, String::new()) };
    if e.tracks.is_some() || info.acodecs.is_empty() {
        return (e, String::new());
    }
    if info.acodecs.len() == opts.tracks_from && t.iter().all(|k| k.src < info.acodecs.len()) {
        e.tracks = Some(t.clone());
        (e, String::new())
    } else {
        let n = info.acodecs.len();
        (e, format!("audio tracks left as they are ({n} track{}, the track choice is for {})", if n == 1 { "" } else { "s" }, opts.tracks_from))
    }
}

/// The audio track to extract: the first one kept in the track editor, else the file's first.
fn first_track(edit: &Edit) -> Option<usize> {
    match &edit.tracks {
        Some(t) => t.first().map(|t| t.src),
        None => Some(0),
    }
}

/// (ffmpeg output args, note) pairs to try in order until one works.
fn build_attempts_with(src: &Path, fmt: &str, opts: &MediaOptions, info: &Info, edit: &Edit) -> Result<Vec<(Vec<String>, String)>> {
    if fmt == "audio" || ENCODED_AUDIO.contains(&fmt) {
        if info.acodec.is_none() {
            return Err("This file has no audio track.".into());
        }
        let Some(track) = first_track(edit) else { return Err("Every audio track was removed in the editor.".into()) };
        let mut base = s(&["-vn", "-sn", "-dn", "-map"]);
        base.push(format!("0:a:{track}"));
        if fmt == "audio" {
            return Ok(vec![([base, s(&["-c:a", "copy"])].concat(), "original audio, not re-encoded".into())]);
        }
        if opts.normalize {
            return Ok(vec![([base, s(LOUDNORM), encode_audio(fmt, opts.audio_bitrate)].concat(), "volume evened out".into())]);
        }
        return Ok(vec![([base, encode_audio(fmt, opts.audio_bitrate)].concat(), String::new())]);
    }
    let Some(vcodec) = info.vcodec.clone() else { return Err("This file has no video track.".into()) };

    if fmt == "gif" {
        let w = if opts.gif_width > 0 { opts.gif_width.min(info.width) } else { info.width };
        let w = if w > 0 { w } else { 480 };
        let h = if info.width > 0 { (((info.height as f64 * w as f64 / info.width as f64) / 2.0).round() as i64 * 2).max(2) } else { -2 };
        let vf = format!(
            "fps={},scale={w}:{h}:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
            opts.gif_fps
        );
        return Ok(vec![(vec!["-an".into(), "-sn".into(), "-filter_complex".into(), vf, "-loop".into(), "0".into()], String::new())]);
    }

    let box_ = container(src, fmt);
    let reencode = reencodes(opts, info);
    if reencode {
        let want = opts.vcodec.as_str();
        let label = codec_label(want);
        let fits = match box_.as_str() {
            "mp4" | "mkv" => true,
            "mov" => want != "av1",
            "webm" => want == "av1",
            "avi" => want == "h264",
            _ => false,
        };
        if !fits {
            return Err(format!(
                "{} can't hold {label} video. Pick MP4 or MKV for {label}.",
                if box_ == "other" { format!("A .{} file", ext_lower(src)) } else { box_.to_uppercase() }
            )
            .into());
        }
    }
    if box_ == "webm" && !reencode && !["vp8", "vp9", "av1"].contains(&vcodec.as_str()) {
        return Err(format!(
            "WebM can only hold VP8/VP9/AV1 video, but this video is {}. Converting would mean re-encoding. MKV or MP4 will work without it.",
            vcodec.to_uppercase()
        )
        .into());
    }
    let mut video = s(&["-map", "0:v:0"]);
    let mut done_as = String::new();
    if reencode {
        let want = opts.vcodec.as_str();
        let Some(enc) = codec_encoder(want) else {
            return Err(format!("Your FFmpeg has no {} encoder. Download FFmpeg again in Settings to get one.", codec_label(want)).into());
        };
        let ten_bit = info.pix_fmt.contains("10") || info.pix_fmt.contains("12");
        video.extend(codec_args(enc, want, &opts.vquality, ten_bit));
        video.extend(s(&["-map_metadata", "0"]));
        done_as = format!(
            "re-encoded {} → {} on your {}{}",
            codec_label(&vcodec).replace("video", &vcodec.to_uppercase()),
            codec_label(want),
            encoder_place(enc),
            if ten_bit && want == "h264" { " (8-bit, so it plays everywhere)" } else { "" }
        );
    } else {
        video.extend(s(&["-c:v", "copy"]));
        if vcodec == "hevc" && (box_ == "mp4" || box_ == "mov") {
            video.extend(s(&["-tag:v", "hvc1"])); // so Apple apps, Premiere, Windows recognise HEVC
        }
    }
    if box_ == "mp4" || box_ == "mov" {
        video.extend(s(&["-movflags", "+faststart"]));
    }
    video.extend(s(&["-avoid_negative_ts", "make_zero"]));
    // audio tracks: all of them as they are, or the ones kept in the editor, in its order, with its labels
    let mut audio: Vec<String> = vec![];
    let mut kept_codecs: Vec<String> = vec![];
    if !opts.remove_audio && info.acodec.is_some() {
        match &edit.tracks {
            None => {
                audio = s(&["-map", "0:a?"]);
                kept_codecs = info.acodecs.clone();
            }
            Some(ts) => {
                let apple = box_ == "mp4" || box_ == "mov";
                // something has to play first: the first kept track when the default one was removed
                let any_default = ts.iter().any(|t| t.default);
                for (n, t) in ts.iter().enumerate() {
                    let default = t.default || (!any_default && n == 0);
                    audio.extend(["-map".into(), format!("0:a:{}", t.src)]);
                    kept_codecs.push(info.acodecs.get(t.src).cloned().unwrap_or_default());
                    let lang = t.language.trim().to_lowercase();
                    audio.extend([format!("-metadata:s:a:{n}"), format!("language={}", if lang.is_empty() { "und" } else { &lang })]);
                    audio.extend([format!("-metadata:s:a:{n}"), format!("title={}", t.title.trim())]);
                    if apple {
                        // MP4/MOV players show the track's handler name
                        audio.extend([format!("-metadata:s:a:{n}"), format!("handler_name={}", if t.title.trim().is_empty() { "SoundHandler" } else { t.title.trim() })]);
                    }
                    audio.extend([format!("-disposition:a:{n}"), if default { "default".into() } else { "0".into() }]);
                }
            }
        }
    }
    let copy_a = if audio.is_empty() { s(&["-an"]) } else { s(&["-c:a", "copy"]) };
    let mut subs = vec![];
    if opts.keep_subtitles && info.subs {
        if box_ == "mkv" {
            subs = s(&["-map", "0:s?", "-c:s", "copy"]);
        } else if box_ == "mp4" || box_ == "mov" {
            subs = s(&["-map", "0:s?", "-c:s", "mov_text"]); // text subs only; image subs fall through to next try
        }
    }
    let mut attempts = vec![];
    if !audio.is_empty() {
        if let Some(ok) = well_supported_audio(&box_) {
            if kept_codecs.iter().any(|c| !ok.contains(&c.as_str())) {
                // e.g. raw PCM in MP4: FFmpeg allows it, but most apps can't play it. Convert just the audio.
                let conv = s(&fallback_audio(&box_).unwrap_or_default());
                let note = if reencode { format!("{done_as}; audio converted for {}", box_.to_uppercase()) } else { format!("video not re-encoded; audio converted for {}", box_.to_uppercase()) };
                if !subs.is_empty() {
                    attempts.push(([video.clone(), audio.clone(), conv.clone(), subs.clone()].concat(), note.clone()));
                }
                attempts.push(([video, audio, conv, s(&["-sn"])].concat(), note));
                return Ok(attempts);
            }
        }
    }
    let base_note = if reencode {
        done_as.clone()
    } else if opts.vcodec != "copy" && !opts.vcodec.is_empty() && fmt != "gif" {
        format!("already {}, no re-encoding", codec_label(&opts.vcodec))
    } else {
        "no re-encoding".to_string()
    };
    if !subs.is_empty() {
        attempts.push(([video.clone(), audio.clone(), copy_a.clone(), subs.clone()].concat(), base_note.clone()));
    }
    let note = format!("{base_note}{}", if subs.is_empty() { "" } else { ", subtitles dropped" });
    attempts.push(([video.clone(), audio.clone(), copy_a, s(&["-sn"])].concat(), note));
    if !audio.is_empty() {
        if let Some(fb) = fallback_audio(&box_) {
            attempts.push((
                [video, audio, s(&fb), s(&["-sn"])].concat(),
                if reencode { format!("{done_as}; audio converted for {}", box_.to_uppercase()) } else { format!("video not re-encoded; audio converted for {}", box_.to_uppercase()) },
            ));
        }
    }
    Ok(attempts)
}

// ---------------------------------------------------------------- running

fn tmp_for(out: &Path) -> PathBuf {
    let st = crate::formats::stem(out);
    let ext = out.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    out.with_file_name(format!("{st}.converting.{ext}"))
}

fn progress_args() -> Vec<String> {
    s(&["-progress", "pipe:1", "-nostats", "-loglevel", "error"])
}

fn run(cmd: Vec<String>, duration: f64, progress: &dyn Fn(f32), ctl: &Control) -> Result<(bool, String)> {
    run_flags(cmd, duration, progress, ctl, NO_WINDOW)
}

/// Like run(), at below-normal priority so the PC stays responsive (archive compression).
/// `args` = everything between `ffmpeg -y` and the output file.
pub fn run_low(args: Vec<String>, out: &Path, duration: f64, progress: &dyn Fn(f32), ctl: &Control) -> Result<(bool, String)> {
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    let mut full = vec![tools()?.0.to_string_lossy().into_owned(), "-hide_banner".into(), "-nostdin".into(), "-y".into()];
    full.extend(args);
    full.extend(progress_args());
    full.push(out.to_string_lossy().into_owned());
    run_flags(full, duration, progress, ctl, NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
}

/// Decode a whole file (or its last `tail` seconds) and report any error: proves an output is intact.
pub fn decode_check(path: &Path, tail: Option<f64>) -> std::result::Result<(), String> {
    let (ffmpeg, _) = tools().map_err(|e| match e {
        MediaError::Failed(s) => s,
        MediaError::Cancelled => "cancelled".into(),
    })?;
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-xerror"]);
    if let Some(t) = tail {
        cmd.args(["-sseof", &format!("-{t:.1}")]);
    }
    let out = cmd
        .arg("-i")
        .arg(path)
        .args(["-map", "0:v:0?", "-map", "0:a?", "-f", "null", "-"])
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() && err.is_empty() {
        Ok(())
    } else {
        Err(if err.is_empty() { "the new file couldn't be decoded".into() } else { err.chars().take(300).collect() })
    }
}

/// Copy one stream out unchanged (e.g. the cover picture of a music file).
pub fn extract_stream(src: &Path, index: i64, out: &Path) -> std::result::Result<(), String> {
    let (ffmpeg, _) = tools().map_err(|e| match e {
        MediaError::Failed(s) => s,
        MediaError::Cancelled => "cancelled".into(),
    })?;
    let ok = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"])
        .arg(src)
        .args(["-map", &format!("0:{index}"), "-c", "copy", "-frames:v", "1", "-f", "image2"])
        .arg(out)
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if ok && out.is_file() {
        Ok(())
    } else {
        Err("couldn't copy the stream".into())
    }
}

// ---------------------------------------------------------------- quality check (archive)

static VMAF: Mutex<Option<bool>> = Mutex::new(None);

/// Does this FFmpeg have the VMAF quality meter? (the full builds do; some minimal builds don't)
pub fn has_vmaf() -> bool {
    if let Some(v) = VMAF.lock().ok().and_then(|g| *g) {
        return v;
    }
    let Ok((ffmpeg, _)) = tools() else { return false };
    let ok = Command::new(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().nth(1) == Some("libvmaf")))
        .unwrap_or(false);
    if let Ok(mut g) = VMAF.lock() {
        *g = Some(ok);
    }
    ok
}

/// Where to measure: the whole video when it's short, otherwise four 5-second stretches spread over it
/// (measured: within 0.1 of the full score, at a third of the time).
pub fn vmaf_windows(duration: f64) -> Vec<(f64, f64)> {
    if duration <= 30.0 {
        vec![(0.0, 0.0)]
    } else {
        [0.1, 0.35, 0.6, 0.85].iter().map(|f| ((duration * f).floor(), 5.0)).collect()
    }
}

/// VMAF score (0-100, 95+ looks the same as the original) of `encoded` against `original`.
/// `vf` is the filter the encode used (deinterlace/crop), applied to the original too so frames line up.
pub fn vmaf_score(encoded: &Path, original: &Path, vf: &str, duration: f64, ctl: &Control) -> std::result::Result<f64, String> {
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    let (ffmpeg, _) = tools().map_err(|e| match e {
        MediaError::Failed(s) => s,
        MediaError::Cancelled => "cancelled".into(),
    })?;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16);
    let pre = if vf.is_empty() { String::new() } else { format!("{vf},") };
    let graph = format!(
        "[0:v]setpts=PTS-STARTPTS,format=yuv420p[d];[1:v]{pre}setpts=PTS-STARTPTS,format=yuv420p[r];[d][r]libvmaf=n_threads={threads}:n_subsample=2"
    );
    let (mut total, mut weight) = (0.0, 0.0);
    for (start, len) in vmaf_windows(duration) {
        if ctl.cancelled() {
            return Err("cancelled".into());
        }
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-nostdin"]);
        for src in [encoded, original] {
            if len > 0.0 {
                cmd.args(["-ss", &format!("{start:.3}"), "-t", &format!("{len:.3}")]);
            }
            cmd.arg("-i").arg(src);
        }
        let out = cmd
            .args(["-lavfi", &graph, "-f", "null", "-"])
            .creation_flags(NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let err = String::from_utf8_lossy(&out.stderr);
        let score = err.lines().find_map(|l| l.split("VMAF score:").nth(1)).and_then(|v| v.trim().parse::<f64>().ok());
        match score {
            Some(v) => {
                let w = if len > 0.0 { len } else { duration.max(1.0) };
                total += v * w;
                weight += w;
            }
            None => return Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("VMAF failed").chars().take(200).collect()),
        }
    }
    if weight == 0.0 {
        return Err("nothing to measure".into());
    }
    Ok(total / weight)
}

/// VMAF of a short encoded sample (the whole of `encoded`) against `original` from `orig_start` on.
pub fn vmaf_sample(encoded: &Path, original: &Path, vf: &str, orig_start: f64, len: f64) -> std::result::Result<f64, String> {
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    let (ffmpeg, _) = tools().map_err(|e| match e {
        MediaError::Failed(s) => s,
        MediaError::Cancelled => "cancelled".into(),
    })?;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16);
    let pre = if vf.is_empty() { String::new() } else { format!("{vf},") };
    let graph = format!("[0:v]setpts=PTS-STARTPTS,format=yuv420p[d];[1:v]{pre}setpts=PTS-STARTPTS,format=yuv420p[r];[d][r]libvmaf=n_threads={threads}");
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(encoded)
        .args(["-ss", &format!("{orig_start:.3}"), "-t", &format!("{len:.3}"), "-i"])
        .arg(original)
        .args(["-lavfi", &graph, "-f", "null", "-"])
        .creation_flags(NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&out.stderr);
    err.lines().find_map(|l| l.split("VMAF score:").nth(1)).and_then(|v| v.trim().parse::<f64>().ok()).ok_or_else(|| "VMAF failed".into())
}

// ---------------------------------------------------------------- re-encoding encoders (archive)

#[derive(Clone, Debug, PartialEq)]
pub struct Encoder {
    pub name: &'static str,  // FFmpeg encoder
    pub label: &'static str, // for people
    pub av1: bool,
    pub gpu: bool,
}

fn has_encoder(list: &str, name: &str) -> bool {
    list.lines().any(|l| l.split_whitespace().nth(1) == Some(name))
}

/// Can this hardware encoder actually run here? (listed ≠ supported: e.g. RTX 30 cards have no AV1 encoder)
fn encoder_works(name: &str) -> bool {
    let Ok((ffmpeg, _)) = tools() else { return false };
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=c=gray:s=640x360:d=0.2", "-c:v", name]);
    if name.ends_with("nvenc") && !name.starts_with("h264") {
        cmd.args(["-pix_fmt", "p010le"]); // 10-bit is what archive compression uses; H.264 on NVENC is 8-bit only
    }
    cmd.args(["-f", "null", "-"]).creation_flags(NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.status().is_ok_and(|s| s.success())
}

static ENCODERS: Mutex<Option<Vec<Encoder>>> = Mutex::new(None);

/// Usable encoders for archive compression, best first: AV1 on the GPU, AV1 on the CPU, then HEVC as a last resort.
pub fn archive_encoders() -> Vec<Encoder> {
    if let Some(v) = ENCODERS.lock().ok().and_then(|g| g.clone()) {
        return v;
    }
    let Ok((ffmpeg, _)) = tools() else { return vec![] };
    let list = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let candidates = [
        Encoder { name: "av1_nvenc", label: "NVIDIA graphics card (AV1)", av1: true, gpu: true },
        Encoder { name: "av1_amf", label: "AMD graphics card (AV1)", av1: true, gpu: true },
        Encoder { name: "av1_qsv", label: "Intel graphics (AV1)", av1: true, gpu: true },
        Encoder { name: "libsvtav1", label: "processor (AV1)", av1: true, gpu: false },
        Encoder { name: "hevc_nvenc", label: "NVIDIA graphics card (H.265)", av1: false, gpu: true },
        Encoder { name: "libx265", label: "processor (H.265)", av1: false, gpu: false },
    ];
    let found: Vec<Encoder> = candidates.into_iter().filter(|e| has_encoder(&list, e.name) && (!e.gpu || encoder_works(e.name))).collect();
    if let Ok(mut g) = ENCODERS.lock() {
        *g = Some(found.clone());
    }
    found
}

/// Run FFmpeg, reporting progress from its `-progress` output. Returns (ok, error tail).
fn run_flags(cmd: Vec<String>, duration: f64, progress: &dyn Fn(f32), ctl: &Control, flags: u32) -> Result<(bool, String)> {
    let (exe, args) = cmd.split_first().ok_or("empty command")?;
    let mut child = Command::new(exe)
        .args(args)
        .creation_flags(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't start FFmpeg: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if let Ok(mut p) = ctl.proc.lock() {
        *p = Some(child);
    }
    if ctl.cancelled() {
        ctl.cancel();
    }
    let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let t2 = tail.clone();
    let err_thread = std::thread::spawn(move || {
        if let Some(mut e) = stderr {
            let mut text = String::new();
            let _ = e.read_to_string(&mut text);
            if let Ok(mut t) = t2.lock() {
                for l in text.lines() {
                    t.push_back(l.to_string());
                    if t.len() > 15 {
                        t.pop_front();
                    }
                }
            }
        }
    });
    if let Some(out) = stdout {
        for line in BufReader::new(out).lines().map_while(std::result::Result::ok) {
            if ctl.cancelled() {
                break;
            }
            if let Some(v) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = v.trim().parse::<i64>() {
                    if duration > 0.0 {
                        progress(((us as f64 / 1e6 / duration) as f32).clamp(0.0, 0.999));
                    }
                }
            }
        }
    }
    let status = ctl.proc.lock().ok().and_then(|mut p| p.take()).and_then(|mut c| c.wait().ok());
    let _ = err_thread.join();
    if ctl.cancelled() {
        return Err(MediaError::Cancelled);
    }
    let msg = tail.lock().map(|t| t.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let msg: String = msg.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
    Ok((status.is_some_and(|s| s.success()), msg))
}

fn finish_tmp(tmp: &Path, out: &Path) -> std::result::Result<(), String> {
    std::fs::rename(tmp, out).or_else(|_| {
        let _ = std::fs::remove_file(out);
        std::fs::rename(tmp, out)
    })
    .map_err(|e| e.to_string())
}

/// Convert one audio/video file. Returns (output path, short note); the output equals `src` when skipped.
#[allow(clippy::too_many_arguments)]
pub fn convert_media(src: &Path, is_audio: bool, out_dir: Option<&Path>, opts: &MediaOptions, progress: &dyn Fn(f32), ctl: &Control, edit: &Edit, name: Option<&str>) -> Result<(PathBuf, String)> {
    let (ffmpeg, _) = tools()?;
    let fmt = opts.fmt.as_str();
    if is_audio && !ENCODED_AUDIO.contains(&fmt) {
        return Err("Audio files can only be converted to audio formats.".into());
    }
    let info = probe(src)?;
    if edit.end > 0.0 && edit.end <= edit.start {
        return Err("The trim end is before the start.".into());
    }
    // the track choice made for all videos applies to videos with the same number of audio tracks
    let (edit, track_note) = if is_audio { (edit.clone(), String::new()) } else { shared_tracks(edit, opts, &info) };
    let edit = &edit;
    if !is_audio && opts.compress_mb > 0 && !ENCODED_AUDIO.contains(&fmt) && fmt != "audio" && fmt != "gif" {
        return compress_to_size(src, out_dir, opts, &info, edit, &ffmpeg, progress, ctl, name);
    }
    let ext = target_ext(src, fmt, &info);
    let same_ext = ext == ext_lower(src);
    let is_video_out = CONTAINERS.contains(&fmt) || fmt == "same";
    let reencode = is_video_out && reencodes(opts, &info);
    if is_video_out && same_ext && !reencode && !edit.trimmed() && edit.rotate == 0 && edit.tracks.is_none() && !opts.remove_audio {
        let already = if opts.vcodec != "copy" { format!("already {} {}", codec_label(&opts.vcodec), ext.to_uppercase()) } else { format!("already {}", ext.to_uppercase()) };
        let extra = if track_note.is_empty() { String::new() } else { format!("; {track_note}") };
        return Ok((src.to_path_buf(), format!("{already} - nothing to change{extra}")));
    }
    if edit.rotate != 0 && is_video_out && !reencode && !matches!(container(src, fmt).as_str(), "mp4" | "mov") {
        return Err("Rotating without re-encoding only works in MP4 or MOV. Pick one of those formats.".into());
    }
    // re-encoded files are named after their codec ("clip_h264.mp4"), replacing an earlier codec tag
    let tag_name;
    let mut name = name;
    let suffix = if same_ext && !reencode { "_edited" } else { "" };
    if reencode && name.is_none() {
        let tag = match opts.vcodec.as_str() {
            "h264" => "_h264",
            "hevc" => "_h265",
            _ => "_av1",
        };
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let lower = stem.to_lowercase();
        let base = ["_h264", "_h265", "_av1"].iter().find(|t| lower.ends_with(*t)).map(|t| &stem[..stem.len() - t.len()]).unwrap_or(&stem);
        tag_name = format!("{base}{tag}");
        name = Some(tag_name.as_str());
    }
    let out = output_path(src, &ext, out_dir, suffix, name);
    if let Some(p) = out.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let tmp = tmp_for(&out);
    let pre = input_args(src, edit, &info, is_video_out);
    let dur = clip_duration(&info, edit);
    let mut error = String::new();
    for (args, mut note) in build_attempts_with(src, fmt, opts, &info, edit)? {
        let mut cmd = vec![ffmpeg.to_string_lossy().into_owned(), "-hide_banner".into(), "-nostdin".into(), "-y".into()];
        cmd.extend(pre.clone());
        cmd.extend(duration_args(edit));
        cmd.extend(args);
        cmd.extend(progress_args());
        cmd.push(tmp.to_string_lossy().into_owned());
        let (ok, err) = match run(cmd, dur, progress, ctl) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        error = err;
        if ok && std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) {
            finish_tmp(&tmp, &out)?;
            if !track_note.is_empty() {
                note = if note.is_empty() { track_note.clone() } else { format!("{note}; {track_note}") };
            }
            if let (Some(t), true) = (&edit.tracks, is_video_out) {
                let kept = if t.is_empty() { "no sound".to_string() } else { format!("{} of {} audio tracks kept", t.len(), info.acodecs.len()) };
                note = if note.is_empty() { kept } else { format!("{note}; {kept}") };
            }
            if edit.trimmed() && is_video_out && !reencode {
                note = if note.is_empty() { "cut at nearest keyframe".into() } else { format!("{note}; cut at nearest keyframe") };
            }
            return Ok((out, note));
        }
        let _ = std::fs::remove_file(&tmp);
        progress(0.0);
    }
    if CONTAINERS.contains(&fmt) && !reencode {
        error = format!(
            "{} can't hold this {} video without re-encoding. Try MKV, which holds almost anything. (FFmpeg: {error})",
            fmt.to_uppercase(),
            info.vcodec.unwrap_or_default().to_uppercase()
        );
    }
    Err(if error.is_empty() { "FFmpeg failed.".to_string() } else { error }.into())
}

/// Opt-in: re-encode with two-pass H.264 so the file lands just under opts.compress_mb.
#[allow(clippy::too_many_arguments)]
fn compress_to_size(src: &Path, out_dir: Option<&Path>, opts: &MediaOptions, info: &Info, edit: &Edit, ffmpeg: &Path, progress: &dyn Fn(f32), ctl: &Control, name: Option<&str>) -> Result<(PathBuf, String)> {
    let dur = clip_duration(info, edit);
    if dur <= 0.0 {
        return Err("Couldn't read the video length.".into());
    }
    let target_bytes = opts.compress_mb as u64 * 1024 * 1024;
    let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(u64::MAX);
    if size <= target_bytes && !edit.trimmed() && edit.rotate == 0 {
        return Ok((src.to_path_buf(), format!("already under {} MB", opts.compress_mb)));
    }
    let total_kbit = opts.compress_mb as f64 * 8192.0 * 0.94; // leave room for container overhead
    let has_audio = info.acodec.is_some() && !opts.remove_audio && first_track(edit).is_some();
    let per_sec = total_kbit / dur;
    let audio_k = if !has_audio { 0 } else if per_sec > 1200.0 { 128 } else if per_sec > 500.0 { 96 } else { 64 };
    let video_k = (per_sec - audio_k as f64) as i64;
    if video_k < 60 {
        return Err(format!(
            "This video is too long to fit in {} MB at watchable quality. Trim it or pick a bigger size.",
            opts.compress_mb
        )
        .into());
    }
    let limit = if video_k < 350 { 480 } else if video_k < 900 { 720 } else if video_k < 2500 { 1080 } else { 0 };
    let (w, h) = (info.width, info.height);
    let mut vf = vec![];
    if limit > 0 && w > 0 && h > 0 && w.min(h) > limit {
        let f = limit as f64 / w.min(h) as f64;
        let sw = ((w as f64 * f / 2.0).round() as i64 * 2).max(2);
        let sh = ((h as f64 * f / 2.0).round() as i64 * 2).max(2);
        vf = vec!["-vf".to_string(), format!("scale={sw}:{sh}:flags=lanczos")];
    }
    let box_ = container(src, &opts.fmt);
    let ext = if ["mp4", "mkv", "mov"].contains(&box_.as_str()) { box_.clone() } else { "mp4".into() };
    let out = output_path(src, &ext, out_dir, "_compressed", name);
    if let Some(p) = out.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let tmp = tmp_for(&out);
    let pre = input_args(src, edit, info, true); // the decoder applies it before encoding
    let t = duration_args(edit);
    let mut v = s(&["-map", "0:v:0", "-c:v", "libx264", "-preset", "medium"]);
    v.extend(["-b:v".to_string(), format!("{video_k}k"), "-pix_fmt".into(), "yuv420p".into()]);
    v.extend(vf.clone());
    let logdir = std::env::temp_dir().join(format!("fc2pass-{}", fastrand::u64(..)));
    let _ = std::fs::create_dir_all(&logdir);
    let log = logdir.join("pass").to_string_lossy().into_owned();
    let ff = ffmpeg.to_string_lossy().into_owned();
    let head = || vec![ff.clone(), "-hide_banner".to_string(), "-nostdin".into(), "-y".into()];
    let p1 = [head(), pre.clone(), t.clone(), v.clone(), s(&["-pass", "1", "-passlogfile"]), vec![log.clone()], s(&["-an", "-f", "null"]), progress_args(), s(&["NUL"])].concat();
    let a = if has_audio { vec!["-map".into(), format!("0:a:{}?", first_track(edit).unwrap_or(0)), "-c:a".into(), "aac".into(), "-b:a".into(), format!("{audio_k}k")] } else { s(&["-an"]) };
    let faststart = if ext == "mp4" || ext == "mov" { s(&["-movflags", "+faststart"]) } else { vec![] };
    let p2 = [head(), pre, t, v, s(&["-pass", "2", "-passlogfile"]), vec![log], a, s(&["-sn"]), faststart, progress_args(), vec![tmp.to_string_lossy().into_owned()]].concat();
    let result = (|| -> Result<()> {
        for (i, cmd) in [p1, p2].into_iter().enumerate() {
            let step = |p: f32| progress(i as f32 * 0.5 + p * 0.5);
            let (ok, err) = run(cmd, dur, &step, ctl)?;
            if !ok {
                return Err(if err.is_empty() { "FFmpeg failed while compressing.".to_string() } else { err }.into());
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&logdir);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    finish_tmp(&tmp, &out)?;
    let mut note = format!("re-encoded at {video_k} kbps");
    if !vf.is_empty() {
        note.push_str(&format!(", scaled to {limit}p"));
    }
    Ok((out, note))
}

/// Join videos end to end without re-encoding (they must share codec, size and audio format).
pub fn join_videos(items: &[(PathBuf, Edit)], out_dir: Option<&Path>, opts: &MediaOptions, progress: &dyn Fn(f32), ctl: &Control, name: Option<&str>) -> Result<(PathBuf, String)> {
    let (ffmpeg, _) = tools()?;
    if items.len() < 2 {
        return Err("Add at least two videos to join.".into());
    }
    let infos: Vec<Info> = items.iter().map(|(p, _)| probe(p)).collect::<Result<_>>()?;
    let first = &infos[0];
    for ((p, _), i) in items.iter().zip(&infos) {
        let checks: [(&str, String, String); 4] = [
            ("video codec", format!("{:?}", i.vcodec), format!("{:?}", first.vcodec)),
            ("width", i.width.to_string(), first.width.to_string()),
            ("height", i.height.to_string(), first.height.to_string()),
            ("audio codec", format!("{:?}", i.acodec), format!("{:?}", first.acodec)),
        ];
        for (label, a, b) in checks {
            if a != b {
                return Err(format!(
                    "Can't join without re-encoding: {} has a different {label} ({} vs {}). Videos must come from the same camera/app settings.",
                    file_name(p),
                    a.trim_start_matches("Some(").trim_end_matches(')').trim_matches('"'),
                    b.trim_start_matches("Some(").trim_end_matches(')').trim_matches('"')
                )
                .into());
            }
        }
    }
    let src0 = &items[0].0;
    let box_ = container(src0, &opts.fmt);
    let ext = if CONTAINERS.contains(&opts.fmt.as_str()) || opts.fmt == "same" { target_ext(src0, &opts.fmt, first) } else { ext_lower(src0) };
    let folder = out_dir.map(Path::to_path_buf).unwrap_or_else(|| src0.parent().unwrap_or(Path::new(".")).to_path_buf());
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let out = output_path(&folder.join(format!("Joined.{ext}")), &ext, Some(&folder), "", name);
    let tmp = tmp_for(&out);
    let listfile = std::env::temp_dir().join(format!("fcjoin-{}.txt", fastrand::u64(..)));
    let mut lines = vec![];
    let mut total = 0.0;
    for ((p, e), i) in items.iter().zip(&infos) {
        lines.push(format!("file '{}'", p.to_string_lossy().replace('\'', "'\\''")));
        if e.start > 0.0 {
            lines.push(format!("inpoint {:.3}", e.start));
        }
        if e.end > 0.0 {
            lines.push(format!("outpoint {:.3}", e.end));
        }
        total += clip_duration(i, e);
    }
    std::fs::write(&listfile, lines.join("\n") + "\n").map_err(|e| e.to_string())?;
    let audio = if opts.remove_audio || first.acodec.is_none() { vec![] } else { s(&["-map", "0:a?"]) };
    let mut cmd = vec![ffmpeg.to_string_lossy().into_owned()];
    cmd.extend(s(&["-hide_banner", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"]));
    cmd.push(listfile.to_string_lossy().into_owned());
    cmd.extend(s(&["-map", "0:v:0"]));
    let no_audio = audio.is_empty();
    cmd.extend(audio);
    cmd.extend(s(&["-c", "copy"]));
    if no_audio {
        cmd.push("-an".into());
    }
    cmd.push("-sn".into());
    if box_ == "mp4" || box_ == "mov" {
        cmd.extend(s(&["-movflags", "+faststart"]));
    }
    cmd.extend(progress_args());
    cmd.push(tmp.to_string_lossy().into_owned());
    let r = run(cmd, total, progress, ctl);
    let _ = std::fs::remove_file(&listfile);
    let (ok, err) = match r {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if !ok || !tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
        return Err(if err.is_empty() { "FFmpeg couldn't join these videos.".to_string() } else { err }.into());
    }
    finish_tmp(&tmp, &out)?;
    Ok((out, format!("{} videos joined, no re-encoding", items.len())))
}

/// Join audio files end to end into one file of the chosen format (any mix of formats works).
pub fn join_audio(items: &[(PathBuf, Edit)], out_dir: Option<&Path>, opts: &MediaOptions, progress: &dyn Fn(f32), ctl: &Control, name: Option<&str>) -> Result<(PathBuf, String)> {
    let (ffmpeg, _) = tools()?;
    if items.len() < 2 {
        return Err("Add at least two audio files to join.".into());
    }
    let fmt = if ENCODED_AUDIO.contains(&opts.fmt.as_str()) { opts.fmt.clone() } else { "mp3".into() };
    let mut inputs: Vec<String> = vec![];
    let mut chains = vec![];
    let mut total = 0.0;
    for (i, (path, e)) in items.iter().enumerate() {
        let info = probe(path)?;
        if info.acodec.is_none() {
            return Err(format!("{} has no audio.", file_name(path)).into());
        }
        let mut args = input_args(path, e, &info, false);
        if e.end > 0.0 {
            let at = args.len() - 2; // -t belongs before its -i
            args.splice(at..at, ["-t".to_string(), format!("{:.3}", (e.end - e.start).max(0.05))]);
        }
        inputs.extend(args);
        total += clip_duration(&info, e);
        // same sample rate / channel layout so the files can be glued together
        chains.push(format!("[{i}:a:0]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo[a{i}]"));
    }
    let n = items.len();
    let mut graph = format!("{};{}concat=n={n}:v=0:a=1[cat]", chains.join(";"), (0..n).map(|i| format!("[a{i}]")).collect::<String>());
    let label = if opts.normalize {
        graph.push_str(";[cat]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000[out]");
        "[out]"
    } else {
        "[cat]"
    };
    let src0 = &items[0].0;
    let folder = out_dir.map(Path::to_path_buf).unwrap_or_else(|| src0.parent().unwrap_or(Path::new(".")).to_path_buf());
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let out = output_path(&folder.join(format!("Joined.{fmt}")), &fmt, Some(&folder), "", name);
    let tmp = tmp_for(&out);
    let mut cmd = vec![ffmpeg.to_string_lossy().into_owned(), "-hide_banner".into(), "-nostdin".into(), "-y".into()];
    cmd.extend(inputs);
    cmd.extend(["-filter_complex".to_string(), graph, "-map".into(), label.into()]);
    cmd.extend(encode_audio(&fmt, opts.audio_bitrate));
    cmd.extend(progress_args());
    cmd.push(tmp.to_string_lossy().into_owned());
    let (ok, err) = match run(cmd, total, progress, ctl) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if !ok || !tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
        return Err(if err.is_empty() { "FFmpeg couldn't join these files.".to_string() } else { err }.into());
    }
    finish_tmp(&tmp, &out)?;
    Ok((out, format!("{n} files joined{}", if opts.normalize { ", volume evened out" } else { "" })))
}

/// One video frame at `t` seconds, scaled to `width` (for the trim window's preview).
pub fn frame_at(src: &Path, t: f64, width: u32) -> Option<image::RgbaImage> {
    let (ffmpeg, _) = find_ffmpeg()?;
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss", &format!("{:.3}", t.max(0.0)), "-i"])
        .arg(src)
        .args(["-frames:v", "1", "-vf", &format!("scale={width}:-2"), "-f", "image2pipe", "-c:v", "png", "-"])
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    image::load_from_memory(&out.stdout).ok().map(|i| i.to_rgba8())
}

static PROBE_CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, Info>>> = OnceLock::new();

/// probe() with a small in-memory cache (the trim window probes the same file repeatedly).
pub fn probe_cached(src: &Path) -> Result<Info> {
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new(Default::default()));
    if let Some(i) = cache.lock().ok().and_then(|c| c.get(src).cloned()) {
        return Ok(i);
    }
    let i = probe(src)?;
    if let Ok(mut c) = cache.lock() {
        c.insert(src.to_path_buf(), i.clone());
    }
    Ok(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(v: &str, a: &str) -> Info {
        Info { duration: 10.0, width: 1920, height: 1080, vcodec: Some(v.into()), acodec: Some(a.into()), acodecs: vec![a.into()], subs: false, rotation: 0, pix_fmt: "yuv420p".into() }
    }

    #[test]
    fn shared_track_choice() {
        let mut i = info("h264", "aac");
        i.acodecs = vec!["aac".into(), "ac3".into(), "opus".into()];
        let t = vec![TrackEdit { src: 1, ..Default::default() }];
        let o = MediaOptions { tracks: Some(t.clone()), tracks_from: 3, ..Default::default() };
        assert_eq!(shared_tracks(&Edit::default(), &o, &i).0.tracks, Some(t.clone()));
        // a file's own choice wins
        let own = Edit { tracks: Some(vec![]), ..Default::default() };
        assert_eq!(shared_tracks(&own, &o, &i).0.tracks, Some(vec![]));
        // different number of tracks: left alone, with a note
        i.acodecs.pop();
        let (e, note) = shared_tracks(&Edit::default(), &o, &i);
        assert!(e.tracks.is_none() && !note.is_empty());
    }

    #[test]
    fn track_choice_survives_saving() {
        let o = MediaOptions { tracks: Some(vec![TrackEdit { src: 1, language: "jpn".into(), title: "JP".into(), default: true }]), tracks_from: 3, ..Default::default() };
        let back = crate::settings::fill(&MediaOptions::default(), &serde_json::to_value(&o).unwrap());
        assert_eq!(back.tracks, o.tracks);
        assert_eq!(back.tracks_from, 3);
    }

    #[test]
    fn track_edit_args() {
        let mut i = info("h264", "aac");
        i.acodecs = vec!["aac".into(), "ac3".into(), "opus".into()];
        let edit = Edit {
            tracks: Some(vec![
                TrackEdit { src: 2, language: "eng".into(), title: "Commentary".into(), default: false },
                TrackEdit { src: 0, language: "".into(), title: "".into(), default: true },
            ]),
            ..Default::default()
        };
        let a = build_attempts_with(Path::new("x.mkv"), "mkv", &MediaOptions::default(), &i, &edit).unwrap();
        let args = a[0].0.join(" ");
        assert!(args.contains("-map 0:a:2") && args.contains("-map 0:a:0") && !args.contains("0:a:1") && !args.contains("0:a?"), "{args}");
        assert!(args.find("0:a:2").unwrap() < args.find("0:a:0").unwrap(), "order kept");
        assert!(args.contains("-metadata:s:a:0 title=Commentary") && args.contains("-metadata:s:a:1 language=und"), "{args}");
        assert!(args.contains("-disposition:a:0 0") && args.contains("-disposition:a:1 default"), "{args}");
        // default track removed: the first kept one plays first
        let nodef = Edit { tracks: Some(vec![TrackEdit { src: 1, ..Default::default() }, TrackEdit { src: 2, ..Default::default() }]), ..Default::default() };
        let a = build_attempts_with(Path::new("x.mkv"), "mkv", &MediaOptions::default(), &i, &nodef).unwrap();
        let args = a[0].0.join(" ");
        assert!(args.contains("-disposition:a:0 default") && args.contains("-disposition:a:1 0"), "{args}");
        // nothing kept: no sound
        let none = Edit { tracks: Some(vec![]), ..Default::default() };
        let a = build_attempts_with(Path::new("x.mkv"), "mkv", &MediaOptions::default(), &i, &none).unwrap();
        assert!(a[0].0.contains(&"-an".to_string()));
        // extracting audio takes the first kept track
        let a = build_attempts_with(Path::new("x.mkv"), "audio", &MediaOptions::default(), &i, &edit).unwrap();
        assert!(a[0].0.join(" ").contains("-map 0:a:2"));
        // Opus kept in MP4 that only takes some codecs: the audio gets converted rather than failing
        let a = build_attempts_with(Path::new("x.mkv"), "mp4", &MediaOptions::default(), &i, &edit).unwrap();
        println!("{:?}", a.iter().map(|x| x.1.clone()).collect::<Vec<_>>());
    }

    /// Real FFmpeg: a 3-track MKV, tracks reordered / removed / renamed, written as MKV and MP4.
    #[test]
    #[ignore]
    fn audio_track_editing() {
        let Ok((ffmpeg, _)) = tools() else { panic!("needs FFmpeg") };
        let dir = std::env::temp_dir().join(format!("fc-tracks-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("movie.mkv");
        let st = Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25", "-f", "lavfi", "-i", "sine=frequency=440", "-f", "lavfi", "-i", "sine=frequency=660", "-f", "lavfi", "-i", "sine=frequency=880", "-t", "5"])
            .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-c:v", "libx264", "-c:a:0", "aac", "-ac:a:0", "2", "-c:a:1", "ac3", "-ac:a:1", "6", "-c:a:2", "libopus"])
            .args(["-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=Stereo", "-metadata:s:a:1", "language=jpn", "-metadata:s:a:1", "title=Surround", "-metadata:s:a:2", "language=eng", "-metadata:s:a:2", "title=Director"])
            .args(["-disposition:a:0", "default", "-disposition:a:1", "0", "-disposition:a:2", "0"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let t = audio_tracks(&src).unwrap();
        for x in &t {
            println!("found  {} · {} · {} · default {}", x.summary(), x.language, x.title, x.default);
        }
        assert_eq!(t.len(), 3);
        assert_eq!((t[1].language.as_str(), t[1].title.as_str(), t[1].channels), ("jpn", "Surround", 6));
        assert!(t[0].default && !t[1].default);
        // Japanese surround first and default, the director's track renamed, the stereo one removed
        let edit = Edit {
            tracks: Some(vec![
                TrackEdit { src: 1, language: "jpn".into(), title: "Japanese 5.1".into(), default: true },
                TrackEdit { src: 2, language: "eng".into(), title: "Commentary".into(), default: false },
            ]),
            ..Default::default()
        };
        for fmt in ["same", "mp4"] {
            let o = MediaOptions { fmt: fmt.into(), ..Default::default() };
            let (out, note) = convert_media(&src, false, Some(&dir), &o, &|_| {}, &Control::default(), &edit, None).unwrap();
            let t = audio_tracks(&out).unwrap();
            println!("{} ({note}):", file_name_of(&out));
            for x in &t {
                println!("  {} · {} · {} · default {}", x.summary(), x.language, x.title, x.default);
            }
            assert_eq!(t.len(), 2);
            assert_eq!(t[0].language, "jpn");
            assert_eq!(t[0].channels, 6);
            assert!(t[0].default && !t[1].default, "default moved");
            assert_eq!(t[0].title, "Japanese 5.1");
            assert_eq!(t[1].title, "Commentary");
            decode_check(&out, None).unwrap();
        }
        // the same choice for all videos: applies to another 3-track video, not to a 2-track one
        let other = dir.join("episode 2.mkv");
        std::fs::copy(&src, &other).unwrap();
        let two = dir.join("two tracks.mkv");
        let st = Command::new(&ffmpeg).args(["-v", "error", "-y", "-i"]).arg(&src).args(["-map", "0:v", "-map", "0:a:0", "-map", "0:a:1", "-c", "copy"]).arg(&two).status().unwrap();
        assert!(st.success());
        let o = MediaOptions { fmt: "mkv".into(), tracks: edit.tracks.clone(), tracks_from: 3, ..Default::default() };
        let (out, _) = convert_media(&other, false, Some(&dir), &o, &|_| {}, &Control::default(), &Edit::default(), None).unwrap();
        let t = audio_tracks(&out).unwrap();
        assert_eq!(t.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), vec!["Japanese 5.1", "Commentary"]);
        let (out, note) = convert_media(&two, false, Some(&dir), &o, &|_| {}, &Control::default(), &Edit::default(), None).unwrap();
        println!("2-track file: {note}");
        assert_eq!(audio_tracks(&out).unwrap().len(), 2, "left as it was");
        assert!(note.contains("left as they are"), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codec_choice_rules() {
        let o = |c: &str| MediaOptions { vcodec: c.into(), ..Default::default() };
        assert!(!reencodes(&o("copy"), &info("av1", "aac")));
        assert!(!reencodes(&o("h264"), &info("h264", "aac")), "already H.264: just copied");
        assert!(reencodes(&o("h264"), &info("av1", "aac")));
        // containers that can't hold the codec say so instead of failing in FFmpeg
        assert!(build_attempts(Path::new("x.mp4"), "webm", &o("h264"), &info("av1", "opus")).is_err());
        assert!(build_attempts(Path::new("x.mp4"), "avi", &o("hevc"), &info("h264", "aac")).is_err());
        assert!(build_attempts(Path::new("x.wmv"), "same", &o("h264"), &info("wmv3", "wmav2")).is_err());
        // 10-bit stays 10-bit for H.265, H.264 goes 8-bit
        assert!(codec_args("libx265", "hevc", "high", true).contains(&"yuv420p10le".to_string()));
        assert!(codec_args("libx264", "h264", "high", true).contains(&"yuv420p".to_string()));
        assert!(codec_args("hevc_nvenc", "hevc", "high", false).contains(&"hvc1".to_string()));
    }

    /// Real FFmpeg: AV1 -> H.264 -> H.265 -> AV1 with the chosen (GPU if possible) encoders, and every
    /// processor encoder directly. Each result is checked for codec, length and that it decodes to the end.
    #[test]
    #[ignore]
    fn codec_round_trip() {
        let Ok((ffmpeg, _)) = tools() else { panic!("needs FFmpeg") };
        let dir = std::env::temp_dir().join(format!("fc-codec-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mkv");
        let st = Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30", "-f", "lavfi", "-i", "sine", "-t", "5", "-c:v", "libsvtav1", "-crf", "30", "-c:a", "libopus"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success());
        let check = |p: &Path, want: &str| {
            let i = probe(p).unwrap();
            assert_eq!(i.vcodec.as_deref(), Some(want), "{}", p.display());
            assert!((i.duration - 5.0).abs() < 0.3, "{} lasts {}", p.display(), i.duration);
            assert!(i.acodec.is_some(), "sound kept");
            decode_check(p, None).unwrap();
        };
        check(&src, "av1");
        let mut cur = src.clone();
        for (codec, fmt) in [("h264", "mp4"), ("hevc", "mp4"), ("av1", "mkv"), ("h264", "mov")] {
            let o = MediaOptions { fmt: fmt.into(), vcodec: codec.into(), ..Default::default() };
            let (out, note) = convert_media(&cur, false, Some(&dir), &o, &|_| {}, &Control::default(), &Edit::default(), None).unwrap();
            println!("{} -> {}: {note} ({} KB)", file_name_of(&cur), file_name_of(&out), std::fs::metadata(&out).unwrap().len() / 1024);
            assert!(note.contains("re-encoded"), "{note}");
            check(&out, codec);
            cur = out;
        }
        // asking for the codec it already has: only remuxed
        let o = MediaOptions { fmt: "mkv".into(), vcodec: "h264".into(), ..Default::default() };
        let (out, note) = convert_media(&cur, false, Some(&dir), &o, &|_| {}, &Control::default(), &Edit::default(), None).unwrap();
        assert!(note.contains("no re-encoding"), "{note}");
        check(&out, "h264");
        // the processor encoders, directly
        for (enc, codec) in [("libx264", "h264"), ("libx265", "hevc"), ("libsvtav1", "av1")] {
            let out = dir.join(format!("cpu-{enc}.mkv"));
            let mut cmd = vec!["-v".to_string(), "error".into(), "-y".into(), "-i".into(), src.to_string_lossy().into_owned(), "-map".into(), "0".into()];
            cmd.extend(codec_args(enc, codec, "high", false));
            cmd.extend(["-c:a".into(), "copy".into(), out.to_string_lossy().into_owned()]);
            assert!(Command::new(&ffmpeg).args(&cmd).status().unwrap().success(), "{enc}");
            check(&out, codec);
            println!("{enc}: {} KB", std::fs::metadata(&out).unwrap().len() / 1024);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn file_name_of(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn mp4_copy_attempts() {
        let o = MediaOptions::default();
        let a = build_attempts(Path::new("x.mkv"), "mp4", &o, &info("h264", "aac")).unwrap();
        assert!(a[0].0.contains(&"copy".to_string()));
        assert!(a[0].0.contains(&"+faststart".to_string()));
    }

    #[test]
    fn pcm_in_mp4_converts_audio() {
        let o = MediaOptions::default();
        let a = build_attempts(Path::new("x.mov"), "mp4", &o, &info("h264", "pcm_s16le")).unwrap();
        assert!(a[0].0.contains(&"aac".to_string()));
    }

    #[test]
    fn webm_rejects_h264() {
        let o = MediaOptions::default();
        assert!(build_attempts(Path::new("x.mp4"), "webm", &o, &info("h264", "aac")).is_err());
    }

    #[test]
    fn rotation_arg() {
        let e = Edit { rotate: 90, ..Default::default() };
        let args = input_args(Path::new("a.mp4"), &e, &info("h264", "aac"), true);
        assert_eq!(args[..2], ["-display_rotation:v:0".to_string(), "-90".to_string()]);
    }
}
