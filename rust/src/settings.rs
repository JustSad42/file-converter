//! Settings and presets. Stored in %APPDATA%\FileConverter\settings.json, the same file (and format)
//! the earlier Python version used, so existing settings and presets carry over.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;

use crate::formats::Kind;

pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("FILECONVERTER_CONFIG_DIR") {
        return PathBuf::from(d); // tests use a scratch folder
    }
    #[cfg(windows)]
    return std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("FileConverter");
    #[cfg(target_os = "macos")]
    return std::env::home_dir().unwrap_or_else(std::env::temp_dir)
        .join("Library/Application Support/File Converter");
}

pub fn local_dir() -> PathBuf {
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(config_dir).join("FileConverter");
    #[cfg(target_os = "macos")]
    return config_dir();
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ImageOptions {
    pub fmt: String,
    pub quality: i64,
    pub max_width: i64,
    pub max_height: i64,
    pub strip_metadata: bool,
    pub target_kb: i64,
    pub png_reduce_colors: bool,
    pub combine_pdf: bool,
    pub wm_enabled: bool,
    pub wm_text: String,
    pub wm_image: String,
    pub wm_position: String,
    pub wm_opacity: i64,
    pub wm_size: i64,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            fmt: "same".into(),
            quality: 82,
            max_width: 0,
            max_height: 0,
            strip_metadata: true,
            target_kb: 0,
            png_reduce_colors: false,
            combine_pdf: false,
            wm_enabled: false,
            wm_text: String::new(),
            wm_image: String::new(),
            wm_position: "br".into(),
            wm_opacity: 60,
            wm_size: 25,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MediaOptions {
    pub fmt: String,
    pub remove_audio: bool,
    pub keep_subtitles: bool,
    pub audio_bitrate: i64,
    pub gif_fps: i64,
    pub gif_width: i64,
    pub compress_mb: i64,
    pub join: bool,
    pub normalize: bool,
    /// "copy" (keep the video as it is) | "h264" | "hevc" | "av1": re-encode to this codec
    pub vcodec: String,
    /// for re-encoding: "best" | "high" | "small"
    pub vquality: String,
    /// audio tracks to keep for every video (from the track editor's "Use for all videos"), in output order
    pub tracks: Option<Vec<crate::media::TrackEdit>>,
    /// it applies to videos with this many audio tracks (the layout it was made from)
    pub tracks_from: usize,
}

impl Default for MediaOptions {
    fn default() -> Self {
        Self {
            fmt: "mp4".into(),
            remove_audio: false,
            keep_subtitles: true,
            audio_bitrate: 192,
            gif_fps: 12,
            gif_width: 480,
            compress_mb: 0,
            join: false,
            normalize: false,
            vcodec: "copy".into(),
            vquality: "high".into(),
            tracks: None,
            tracks_from: 0,
        }
    }
}

impl MediaOptions {
    pub fn audio_default() -> Self {
        Self { fmt: "mp3".into(), ..Default::default() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PdfOptions {
    pub fmt: String,
    pub dpi: i64,
    pub quality: i64,
    pub max_px: i64,
    /// black-and-white scan pages -> 1 bit per pixel (CCITT G4), much smaller with sharp text
    pub bilevel: bool,
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self { fmt: "png".into(), dpi: 150, quality: 75, max_px: 2000, bilevel: false }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeneralOptions {
    pub recycle_originals: bool,
    pub keep_dates: bool,
    pub notify: bool,
    pub copy_result: bool,
    pub name_pattern: String,
    pub subfolder: String,
    pub recent_dirs: Vec<String>,
    pub hotkey: String,
    pub hotkey_format: String,
    pub check_updates: bool,
    pub last_update_check: String,
}

impl Default for GeneralOptions {
    fn default() -> Self {
        Self {
            recycle_originals: false,
            keep_dates: true,
            notify: true,
            copy_result: false,
            name_pattern: "{name}".into(),
            subfolder: String::new(),
            recent_dirs: vec![],
            hotkey: "win+alt+v".into(),
            hotkey_format: "jpg".into(),
            check_updates: true,
            last_update_check: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct WatchOptions {
    pub enabled: bool,
    pub folder: String,
    pub preset: String,
    pub start_with_windows: bool,
}

/// Archive compression: folders whose pictures, videos, audio and PDFs are shrunk in place.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ArchiveOptions {
    pub folders: Vec<String>,
    pub videos: bool,
    pub photos: bool,
    pub graphics: bool,
    pub audio: bool,
    pub pdfs: bool,
    /// "best" | "high" | "small"
    pub video_quality: String,
    /// "gpu" (fastest, falls back to the processor) | "cpu" (smaller files, slower)
    pub video_encoder: String,
    pub photo_quality: i64,
    /// "avif" (smallest) | "jxl_lossless" (identical picture, ~20% smaller) | "jxl" (JPEG XL, smallest and faster)
    pub photo_format: String,
    /// "flac" (WAV/AIFF -> FLAC, identical sound) | "opus" (WAV/AIFF/FLAC/ALAC -> Opus, ~10x smaller listening copies)
    pub audio_format: String,
    /// iPhone photos (HEIC) -> JPEG XL, so they open without the HEVC extension; only when not bigger
    pub heic_to_jxl: bool,
    /// spot screen recordings and encode them with settings tuned for text and still content
    pub screen_mode: bool,
    /// compress the photos inside ZIP files (the ZIP is rebuilt)
    pub zips: bool,
    /// measure each new video against the original (VMAF) and redo it at higher quality if it falls short
    pub quality_check: bool,
    /// keep a result only if it's at least this many percent smaller
    pub min_saving: i64,
    /// run by itself when the PC is idle
    pub auto: bool,
    pub idle_minutes: i64,
    /// only between these hours (auto runs)
    pub window: bool,
    pub from_hour: i64,
    pub to_hour: i64,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            folders: vec![],
            videos: true,
            photos: true,
            graphics: true,
            audio: true,
            pdfs: true,
            video_quality: "high".into(),
            video_encoder: "gpu".into(),
            photo_quality: 80,
            photo_format: "avif".into(),
            quality_check: true,
            screen_mode: true,
            zips: false,
            audio_format: "flac".into(),
            heic_to_jxl: false,
            min_saving: 10,
            auto: false,
            idle_minutes: 10,
            window: false,
            from_hour: 1,
            to_hour: 7,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Settings {
    pub image: ImageOptions,
    pub video: MediaOptions,
    pub audio: MediaOptions,
    pub pdf: PdfOptions,
    pub general: GeneralOptions,
    pub watch: WatchOptions,
    pub archive: ArchiveOptions,
    pub out_dir: String,
    /// name -> {"kinds": [...], "image": {...}, ...}; kept as JSON so the order and unknown keys survive.
    pub presets: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            image: ImageOptions::default(),
            video: MediaOptions::default(),
            audio: MediaOptions::audio_default(),
            pdf: PdfOptions::default(),
            general: GeneralOptions::default(),
            watch: WatchOptions::default(),
            archive: ArchiveOptions::default(),
            out_dir: String::new(),
            presets: default_presets(),
        }
    }
}

pub fn default_presets() -> Map<String, Value> {
    let v = serde_json::json!({
        "Email photos": {"kinds": ["image"], "image": {"fmt": "jpg", "quality": 80, "max_width": 1920,
                          "max_height": 1920, "target_kb": 500, "strip_metadata": true}},
        "Web images": {"kinds": ["image"], "image": {"fmt": "webp", "quality": 80, "max_width": 2560,
                        "max_height": 2560, "target_kb": 0, "strip_metadata": true}},
        "Shrink photos (same format)": {"kinds": ["image"], "image": {"fmt": "same", "quality": 80, "max_width": 3840,
                                         "max_height": 3840, "target_kb": 0}},
        "Discord video (10 MB)": {"kinds": ["video"], "video": {"fmt": "mp4", "compress_mb": 10, "join": false}},
    });
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn same_type(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.is_f64() == y.is_f64(),
        (Value::String(_), Value::String(_)) | (Value::Bool(_), Value::Bool(_)) => true,
        (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_)) => true,
        _ => false,
    }
}

/// Copy fields from `data` onto `base`, only where the JSON type matches (a bad value keeps the default).
pub fn fill<T: Serialize + DeserializeOwned + Clone>(base: &T, data: &Value) -> T {
    let (Ok(Value::Object(mut cur)), Value::Object(new)) = (serde_json::to_value(base), data) else {
        return base.clone();
    };
    for (k, v) in new {
        if let Some(old) = cur.get(k) {
            // optional settings (None by default) take whatever was saved; serde checks it below
            if same_type(old, v) || old.is_null() {
                cur.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::from_value(Value::Object(cur)).unwrap_or_else(|_| base.clone())
}

impl Settings {
    pub fn file() -> PathBuf {
        config_dir().join("settings.json")
    }

    pub fn load() -> Settings {
        let mut s = Settings::default();
        let Ok(text) = std::fs::read_to_string(Self::file()) else { return s };
        let Ok(data) = serde_json::from_str::<Value>(&text) else { return s };
        let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
        s.image = fill(&s.image, &get("image"));
        s.video = fill(&s.video, &get("video"));
        s.audio = fill(&s.audio, &get("audio"));
        s.pdf = fill(&s.pdf, &get("pdf"));
        s.general = fill(&s.general, &get("general"));
        s.watch = fill(&s.watch, &get("watch"));
        s.archive = fill(&s.archive, &get("archive"));
        s.out_dir = data.get("out_dir").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(Value::Object(p)) = data.get("presets") {
            s.presets = p.clone();
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("settings.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, Self::file())
    }

    pub fn preset_kinds(&self, name: &str) -> Vec<Kind> {
        self.presets
            .get(name)
            .and_then(|p| p.get("kinds"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|k| k.as_str().and_then(Kind::from_key)).collect())
            .unwrap_or_default()
    }

    /// A copy of these settings with a preset's options applied.
    pub fn with_preset(&self, name: &str) -> Settings {
        let mut s = self.clone();
        let Some(p) = self.presets.get(name) else { return s };
        for kind in self.preset_kinds(name) {
            let Some(data) = p.get(kind.key()).filter(|v| v.is_object()) else { continue };
            // unspecified options use defaults, not leftovers
            match kind {
                Kind::Image => s.image = fill(&ImageOptions::default(), data),
                Kind::Video => s.video = fill(&MediaOptions::default(), data),
                Kind::Audio => s.audio = fill(&MediaOptions::audio_default(), data),
                Kind::Pdf => s.pdf = fill(&PdfOptions::default(), data),
            }
        }
        s
    }

    pub fn snapshot_preset(&self, kinds: &[Kind]) -> Value {
        let mut p = Map::new();
        p.insert("kinds".into(), Value::Array(kinds.iter().map(|k| Value::String(k.key().into())).collect()));
        for k in kinds {
            let v = match k {
                Kind::Image => serde_json::to_value(&self.image),
                Kind::Video => serde_json::to_value(&self.video),
                Kind::Audio => serde_json::to_value(&self.audio),
                Kind::Pdf => serde_json::to_value(&self.pdf),
            };
            p.insert(k.key().into(), v.unwrap_or(Value::Null));
        }
        Value::Object(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_keeps_defaults_on_bad_types() {
        let o = fill(&ImageOptions::default(), &serde_json::json!({"quality": "high", "fmt": "png", "zzz": 1}));
        assert_eq!(o.quality, 82);
        assert_eq!(o.fmt, "png");
    }

    #[test]
    fn preset_applies() {
        let s = Settings::default().with_preset("Email photos");
        assert_eq!(s.image.fmt, "jpg");
        assert_eq!(s.image.target_kb, 500);
        assert!(!s.image.wm_enabled);
    }
}
