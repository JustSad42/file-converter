//! Which file types the app understands, what it can turn them into, and how output files are named.

use std::path::{Path, PathBuf};

pub const IMAGE_IN: &[&str] = &[
    "jpg", "jpeg", "jfif", "jpe", "png", "apng", "webp", "avif", "heic", "heif", "gif", "bmp", "dib", "tif",
    "tiff", "ico", "tga", "ppm", "pgm", "pbm", "pcx", "psd", "dds", "jp2", "j2k", "qoi",
];
pub const VIDEO_IN: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "avi", "wmv", "webm", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "3g2",
    "ogv", "vob", "f4v", "asf", "divx",
];
pub const AUDIO_IN: &[&str] = &[
    "mp3", "wav", "flac", "aac", "m4a", "ogg", "oga", "opus", "wma", "aiff", "aif", "alac", "ape", "amr", "ac3",
    "mka", "wv", "caf",
];
pub const PDF_IN: &[&str] = &["pdf"];

/// (key, label). "same" keeps the format and just compresses.
pub const IMAGE_OUT: &[(&str, &str)] = &[
    ("same", "Compress"), ("jpg", "JPG"), ("png", "PNG"), ("webp", "WebP"), ("avif", "AVIF"), ("heic", "HEIC"),
    ("gif", "GIF"), ("bmp", "BMP"), ("tiff", "TIFF"), ("ico", "ICO"), ("pdf", "PDF"),
];
/// Containers: the video stream is copied, never re-encoded.
pub const VIDEO_OUT: &[(&str, &str)] =
    &[("same", "Keep"), ("mp4", "MP4"), ("mkv", "MKV"), ("mov", "MOV"), ("webm", "WebM"), ("avi", "AVI")];
pub const VIDEO_AUDIO_OUT: &[(&str, &str)] =
    &[("audio", "Original"), ("mp3", "MP3"), ("m4a", "M4A"), ("wav", "WAV"), ("flac", "FLAC")];
pub const AUDIO_OUT: &[(&str, &str)] =
    &[("mp3", "MP3"), ("m4a", "M4A"), ("wav", "WAV"), ("flac", "FLAC"), ("ogg", "OGG"), ("opus", "Opus")];
pub const PDF_OUT: &[(&str, &str)] =
    &[("png", "Pages → PNG"), ("jpg", "Pages → JPG"), ("compress", "Compress PDF"), ("merge", "Merge into one")];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Pdf,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Image, Kind::Video, Kind::Audio, Kind::Pdf];

    pub fn key(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Pdf => "pdf",
        }
    }

    pub fn from_key(k: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|x| x.key() == k)
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Image => "Image",
            Kind::Video => "Video",
            Kind::Audio => "Audio",
            Kind::Pdf => "PDF",
        }
    }

    pub fn is_media(self) -> bool {
        matches!(self, Kind::Video | Kind::Audio)
    }
}

pub fn ext_lower(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

pub fn kind_of(path: &Path) -> Option<Kind> {
    let ext = ext_lower(path);
    let e = ext.as_str();
    if IMAGE_IN.contains(&e) {
        Some(Kind::Image)
    } else if VIDEO_IN.contains(&e) {
        Some(Kind::Video)
    } else if AUDIO_IN.contains(&e) {
        Some(Kind::Audio)
    } else if PDF_IN.contains(&e) {
        Some(Kind::Pdf)
    } else {
        None
    }
}

pub fn human_size(n: f64) -> String {
    let mut n = n;
    for unit in ["B", "KB", "MB", "GB"] {
        if n.abs() < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{n:.0} {unit}") } else { format!("{n:.1} {unit}") };
        }
        n /= 1024.0;
    }
    format!("{n:.1} GB")
}

pub fn pct_text(new: u64, old: u64) -> String {
    let pct = if old > 0 { (new as f64 - old as f64) / old as f64 * 100.0 } else { 0.0 };
    format!("{pct:+.0}%").replace('-', "−")
}

pub fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `path`, or 'name (1).ext', 'name (2).ext'... if it already exists.
pub fn unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let st = stem(&path);
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut i = 1;
    loop {
        let candidate = path.with_file_name(format!("{st} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
        i += 1;
    }
}

/// Where to save a converted file: never overwrites, adds ' (1)' etc. if needed.
/// `name` comes from the user's naming pattern; without one the original name (+ suffix) is used.
pub fn output_path(src: &Path, ext: &str, out_dir: Option<&Path>, suffix: &str, name: Option<&str>) -> PathBuf {
    let folder = out_dir.map(Path::to_path_buf).unwrap_or_else(|| src.parent().unwrap_or(Path::new(".")).to_path_buf());
    if let Some(n) = name {
        return unique_path(folder.join(format!("{n}.{ext}")));
    }
    let st = stem(src);
    let mut target = folder.join(format!("{st}{suffix}.{ext}"));
    if suffix.is_empty() && src.is_file() && same_file(&target, src) {
        target = folder.join(format!("{st}_converted.{ext}")); // same name as the original: make it clear which is new
    }
    unique_path(target)
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

/// 12.5 -> '0:12.5', 3725 -> '1:02:05'.
pub fn fmt_time(sec: f64) -> String {
    let sec = sec.max(0.0);
    let h = (sec / 3600.0).floor();
    let rem = sec - h * 3600.0;
    let m = (rem / 60.0).floor();
    let s = rem - m * 60.0;
    let s_txt = if (s % 1.0).abs() > 1e-9 { format!("{s:04.1}") } else { format!("{:02}", s as u64) };
    if h > 0.0 {
        format!("{}:{:02}:{}", h as u64, m as u64, s_txt)
    } else {
        format!("{}:{}", m as u64, s_txt)
    }
}

/// '1:02:05.5', '2:05', '125', '125.5' -> seconds. None if invalid.
pub fn parse_time(text: &str) -> Option<f64> {
    let parts: Vec<f64> = text.trim().split(':').map(|p| p.trim().parse::<f64>()).collect::<Result<_, _>>().ok()?;
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| *p < 0.0 || !p.is_finite()) {
        return None;
    }
    Some(parts.iter().fold(0.0, |acc, p| acc * 60.0 + p))
}

pub const NAME_TOKENS: &str = "{name} original name · {n} or {nn} number in the batch · {date} · {time} · {format}";

/// Turn a naming pattern like '{name}_web' or 'holiday-{nn}' into a file name (no extension).
/// Returns None for the default pattern, so the usual naming (incl. '_compressed') applies.
pub fn render_name(pattern: &str, src: &Path, n: usize, fmt: &str) -> Option<String> {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "{name}" {
        return None;
    }
    let now = chrono::Local::now();
    let out = pattern
        .replace("{name}", &stem(src))
        .replace("{nn}", &format!("{n:02}"))
        .replace("{n}", &n.to_string())
        .replace("{date}", &now.format("%Y-%m-%d").to_string())
        .replace("{time}", &now.format("%H-%M").to_string())
        .replace("{format}", &fmt.to_uppercase());
    let out: String = out.chars().map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let out = out.trim_matches(|c| c == ' ' || c == '.').to_string();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(fmt_time(12.5), "0:12.5");
        assert_eq!(fmt_time(3725.0), "1:02:05");
        assert_eq!(fmt_time(65.0), "1:05");
        assert_eq!(parse_time("1:02:05.5"), Some(3725.5));
        assert_eq!(parse_time("2:05"), Some(125.0));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time("1:2:3:4"), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(512.0), "512 B");
        assert_eq!(human_size(2048.0), "2.0 KB");
        assert_eq!(pct_text(50, 100), "−50%");
    }

    #[test]
    fn names() {
        let p = Path::new("C:/x/holiday.jpg");
        assert_eq!(render_name("{name}", p, 1, "jpg"), None);
        assert_eq!(render_name("{name}_web", p, 1, "jpg").as_deref(), Some("holiday_web"));
        assert_eq!(render_name("pic-{nn}", p, 3, "jpg").as_deref(), Some("pic-03"));
        assert_eq!(render_name("a:b", p, 3, "jpg").as_deref(), Some("a_b"));
    }
}
