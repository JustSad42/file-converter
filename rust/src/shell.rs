//! Add/remove the Explorer right-click menu (current user only, no admin needed).

use serde_json::{Map, Value};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
use winreg::RegKey;

use crate::formats::{AUDIO_IN, IMAGE_IN, PDF_IN, VIDEO_IN};
use crate::winutil::{command_line, exe_path};

const BASE: &str = r"Software\Classes\SystemFileAssociations";
const FOLDER_KEY: &str = r"Software\Classes\Directory\shell\FileConverter";
const VERB: &str = "FileConverter";

type Entry = (&'static str, &'static str, Option<&'static str>);
const OPEN: Entry = ("open", "Open in File Converter…", None);

fn actions(kind: &str) -> Vec<Entry> {
    let rest: &[Entry] = match kind {
        "image" => &[
            ("jpg", "Convert to JPG", Some("img-jpg")),
            ("png", "Convert to PNG", Some("img-png")),
            ("webp", "Convert to WebP", Some("img-webp")),
            ("pdf", "Convert to PDF", Some("img-pdf")),
            ("compress", "Compress (keep format)", Some("img-compress")),
        ],
        "video" => &[
            ("mp4", "Convert to MP4", Some("vid-mp4")),
            ("mkv", "Convert to MKV", Some("vid-mkv")),
            ("mov", "Convert to MOV", Some("vid-mov")),
            ("h264", "Convert to H.264 (plays everywhere)", Some("vid-h264")),
            ("audio", "Extract audio (original quality)", Some("vid-audio")),
            ("mp3", "Extract audio as MP3", Some("vid-mp3")),
            ("gif", "Make GIF", Some("vid-gif")),
        ],
        "audio" => &[
            ("mp3", "Convert to MP3", Some("aud-mp3")),
            ("m4a", "Convert to M4A", Some("aud-m4a")),
            ("wav", "Convert to WAV", Some("aud-wav")),
            ("flac", "Convert to FLAC", Some("aud-flac")),
        ],
        _ => &[
            ("png", "Save pages as PNG", Some("pdf-png")),
            ("jpg", "Save pages as JPG", Some("pdf-jpg")),
            ("compress", "Compress PDF", Some("pdf-compress")),
            ("merge", "Merge selected PDFs", Some("pdf-merge")),
        ],
    };
    std::iter::once(OPEN).chain(rest.iter().copied()).collect()
}

fn exts(kind: &str) -> &'static [&'static str] {
    match kind {
        "image" => IMAGE_IN,
        "video" => VIDEO_IN,
        "audio" => AUDIO_IN,
        _ => PDF_IN,
    }
}

const KINDS: [&str; 4] = ["image", "video", "audio", "pdf"];

fn hkcu() -> RegKey {
    RegKey::predef(HKEY_CURRENT_USER)
}

fn set_str(path: &str, values: &[(&str, &str)]) -> std::io::Result<()> {
    let (k, _) = hkcu().create_subkey(path)?;
    for (name, val) in values {
        k.set_value(name, &val.to_string())?;
    }
    Ok(())
}

fn refresh_explorer() {
    unsafe {
        windows::Win32::UI::Shell::SHChangeNotify(
            windows::Win32::UI::Shell::SHCNE_ASSOCCHANGED,
            windows::Win32::UI::Shell::SHCNF_IDLIST,
            None,
            None,
        );
    }
}

/// Create the cascading 'File Converter' menu for every supported file type.
pub fn install(presets: &Map<String, Value>) -> std::io::Result<()> {
    let icon = exe_path().to_string_lossy().into_owned();
    uninstall(false); // start clean so removed presets disappear
    for kind in KINDS {
        let mut entries: Vec<(String, String, String, bool)> = vec![];
        for (name, label, action) in actions(kind) {
            let args = match action {
                Some(a) => format!("--quick {a} \"%1\""),
                None => "\"%1\"".into(),
            };
            entries.push((name.into(), label.into(), command_line(&args), action.is_none()));
        }
        for (i, (pname, p)) in presets.iter().enumerate() {
            let kinds = p.get("kinds").and_then(Value::as_array).cloned().unwrap_or_default();
            if kinds.iter().any(|k| k.as_str() == Some(kind)) {
                entries.push((format!("preset{i}"), format!("★  {pname}"), command_line(&format!("--preset \"{pname}\" \"%1\"")), false));
            }
        }
        for ext in exts(kind) {
            let root = format!(r"{BASE}\.{ext}\shell\{VERB}");
            set_str(&root, &[("MUIVerb", "File Converter"), ("Icon", &icon), ("SubCommands", ""), ("MultiSelectModel", "Player")])?;
            for (i, (name, label, cmd, sep_after)) in entries.iter().enumerate() {
                let key = format!(r"{root}\shell\{i:02}{name}");
                set_str(&key, &[("MUIVerb", label), ("MultiSelectModel", "Player")])?;
                if *sep_after {
                    let (k, _) = hkcu().create_subkey(&key)?;
                    k.set_value("CommandFlags", &0x40u32)?; // separator after "Open in…"
                }
                set_str(&format!(r"{key}\command"), &[("", cmd)])?;
            }
        }
    }
    set_str(FOLDER_KEY, &[("MUIVerb", "Open in File Converter"), ("Icon", &icon)])?;
    set_str(&format!(r"{FOLDER_KEY}\command"), &[("", &command_line("\"%1\""))])?;
    refresh_explorer();
    Ok(())
}

pub fn uninstall(refresh: bool) {
    for kind in KINDS {
        for ext in exts(kind) {
            let _ = hkcu().delete_subkey_all(format!(r"{BASE}\.{ext}\shell\{VERB}"));
        }
    }
    let _ = hkcu().delete_subkey_all(FOLDER_KEY);
    if refresh {
        refresh_explorer();
    }
}

pub fn is_installed() -> bool {
    hkcu().open_subkey_with_flags(format!(r"{BASE}\.jpg\shell\{VERB}"), KEY_READ).is_ok()
}

/// Keep the right-click menu's preset entries up to date (only if the menu is on).
pub fn sync(presets: &Map<String, Value>) {
    if is_installed() {
        let _ = install(presets);
    }
}
