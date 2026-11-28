//! Clipboard: read copied files/pictures in, put converted files back out (ready to paste anywhere).

use std::path::{Path, PathBuf};

use image::RgbaImage;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use crate::formats::{kind_of, Kind};
use crate::winutil::wide;

const MARKER: &str = "application/x-fileconverter-result"; // set on clipboard data we put there ourselves

pub enum Payload {
    Files(Vec<PathBuf>),
    Image(RgbaImage),
}

fn format_id(name: &str) -> u32 {
    let w = wide(name);
    unsafe { RegisterClipboardFormatW(PCWSTR(w.as_ptr())) }
}

struct Open;
impl Open {
    fn new() -> Option<Open> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Some(Open);
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        None
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn available(fmt: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(fmt).is_ok() }
}

/// Bytes of a clipboard format (clipboard must be open).
fn data_of(fmt: u32) -> Option<Vec<u8>> {
    unsafe {
        let h = GetClipboardData(fmt).ok()?;
        let g = HGLOBAL(h.0);
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return None;
        }
        let n = GlobalSize(g);
        let v = std::slice::from_raw_parts(p, n).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    }
}

pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn is_ours() -> bool {
    available(format_id(MARKER))
}

fn dib_to_image(dib: &[u8]) -> Option<RgbaImage> {
    if dib.len() < 40 {
        return None;
    }
    let header = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    let bits = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let colors = u32::from_le_bytes(dib[32..36].try_into().ok()?);
    let masks = if compression == 3 && header == 40 { 12 } else { 0 };
    let palette = if bits <= 8 { (if colors == 0 { 1 << bits } else { colors }) * 4 } else { colors * 4 };
    let offset = 14 + header + masks + palette;
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 0]);
    bmp.extend_from_slice(&offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    let mut img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).ok()?.to_rgba8();
    if img.pixels().all(|p| p.0[3] == 0) {
        img.pixels_mut().for_each(|p| p.0[3] = 255); // screenshots often leave alpha at 0
    }
    Some(img)
}

/// What the clipboard holds that we can use: copied files/folders (or copied paths as text),
/// or picture data such as a screenshot or a browser "Copy image".
pub fn read() -> Option<Payload> {
    let _open = Open::new()?;
    if available(CF_HDROP.0 as u32) {
        if let Ok(h) = unsafe { GetClipboardData(CF_HDROP.0 as u32) } {
            let drop = HDROP(h.0);
            let n = unsafe { DragQueryFileW(drop, u32::MAX, None) };
            let mut files = vec![];
            for i in 0..n {
                let len = unsafe { DragQueryFileW(drop, i, None) } as usize;
                let mut buf = vec![0u16; len + 1];
                unsafe { DragQueryFileW(drop, i, Some(&mut buf)) };
                let p = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
                if p.exists() {
                    files.push(p);
                }
            }
            if !files.is_empty() {
                return Some(Payload::Files(files));
            }
        }
    }
    let png = format_id("PNG");
    if available(png) {
        if let Some(img) = data_of(png).and_then(|d| image::load_from_memory(&d).ok()) {
            return Some(Payload::Image(img.to_rgba8()));
        }
    }
    if available(CF_DIB.0 as u32) {
        if let Some(img) = data_of(CF_DIB.0 as u32).and_then(|d| dib_to_image(&d)) {
            return Some(Payload::Image(img));
        }
    }
    if available(CF_UNICODETEXT.0 as u32) {
        // Explorer's "Copy as path" puts quoted paths on the clipboard as text
        let d = data_of(CF_UNICODETEXT.0 as u32)?;
        let u: Vec<u16> = d.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
        let text = String::from_utf16_lossy(&u);
        let paths: Vec<PathBuf> = text
            .lines()
            .map(|l| l.trim().trim_matches('"').trim())
            .filter(|p| !p.is_empty() && p.len() < 400)
            .map(PathBuf::from)
            .filter(|p| p.exists() && (p.is_dir() || kind_of(p).is_some()))
            .collect();
        if !paths.is_empty() {
            return Some(Payload::Files(paths));
        }
    }
    None
}

pub fn describe(p: &Payload) -> String {
    match p {
        Payload::Image(i) => format!("An image ({}×{}) is in your clipboard", i.width(), i.height()),
        Payload::Files(f) if f.len() == 1 => format!("“{}” is in your clipboard", crate::formats::file_name(&f[0])),
        Payload::Files(f) => format!("{} copied files are in your clipboard", f.len()),
    }
}

/// Identify clipboard content so we don't offer the same thing twice.
pub fn signature(p: &Payload) -> String {
    match p {
        Payload::Files(f) => {
            let mut v: Vec<String> = f.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            v.sort();
            format!("files:{}", v.join("|"))
        }
        Payload::Image(img) => {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let (w, ht) = img.dimensions();
            for y in 0..16 {
                for x in 0..16 {
                    img.get_pixel(x * w / 16, y * ht / 16).0.hash(&mut h);
                }
            }
            format!("img:{w}x{ht}:{:x}", h.finish())
        }
    }
}

/// Save pasted image data as a PNG in Pictures\File Converter (so it can be converted like any file).
pub fn save_image(img: &RgbaImage) -> std::io::Result<PathBuf> {
    let folder = crate::winutil::pictures_folder().join("File Converter");
    std::fs::create_dir_all(&folder)?;
    let stamp = chrono::Local::now().format("%Y-%m-%d %H.%M.%S");
    let mut path = folder.join(format!("Pasted {stamp}.png"));
    let mut i = 1;
    while path.exists() {
        path = folder.join(format!("Pasted {stamp} ({i}).png"));
        i += 1;
    }
    img.save(&path).map_err(std::io::Error::other)?;
    Ok(path)
}

fn global(bytes: &[u8]) -> Option<HANDLE> {
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(g);
        Some(HANDLE(g.0))
    }
}

fn put(fmt: u32, bytes: &[u8]) {
    if let Some(h) = global(bytes) {
        unsafe {
            let _ = SetClipboardData(fmt, Some(h));
        }
    }
}

/// Put converted files on the clipboard, ready to paste into Explorer, chats, email, Word...
/// A single image is also copied as picture data so it can be pasted straight into apps like Paint.
/// Returns a short description for the status line ("" if nothing was copied).
pub fn copy_files(paths: &[PathBuf]) -> String {
    let mut seen = std::collections::HashSet::new();
    let paths: Vec<PathBuf> = paths.iter().filter(|p| p.exists() && seen.insert((*p).clone())).cloned().collect();
    if paths.is_empty() {
        return String::new();
    }
    let picture = if paths.len() == 1 && kind_of(&paths[0]) == Some(Kind::Image) {
        crate::images::load_for_display_path(&paths[0]).ok()
    } else {
        None
    };
    let Some(_open) = Open::new() else { return String::new() };
    unsafe {
        let _ = EmptyClipboard();
    }
    // CF_HDROP: DROPFILES header + double-null-terminated wide paths
    let mut drop: Vec<u8> = vec![];
    drop.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    drop.extend_from_slice(&[0; 8]); // pt
    drop.extend_from_slice(&0u32.to_le_bytes()); // fNC
    drop.extend_from_slice(&1u32.to_le_bytes()); // fWide
    for p in &paths {
        for u in p.to_string_lossy().encode_utf16() {
            drop.extend_from_slice(&u.to_le_bytes());
        }
        drop.extend_from_slice(&[0, 0]);
    }
    drop.extend_from_slice(&[0, 0]);
    put(CF_HDROP.0 as u32, &drop);
    put(format_id("Preferred DropEffect"), &1u32.to_le_bytes()); // paste = copy, never move the file
    put(format_id(MARKER), b"1");
    if let Some(img) = picture {
        let (w, h) = img.dimensions();
        let mut dib: Vec<u8> = vec![];
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(w as i32).to_le_bytes());
        dib.extend_from_slice(&(h as i32).to_le_bytes()); // bottom-up
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        for y in (0..h).rev() {
            for x in 0..w {
                let p = img.get_pixel(x, y).0;
                dib.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
            }
        }
        put(CF_DIB.0 as u32, &dib);
        let mut png = std::io::Cursor::new(Vec::new());
        if image::DynamicImage::ImageRgba8(img).write_to(&mut png, image::ImageFormat::Png).is_ok() {
            put(format_id("PNG"), png.get_ref());
        }
    }
    if paths.len() == 1 {
        format!("“{}”", crate::formats::file_name(&paths[0]))
    } else {
        format!("{} files", paths.len())
    }
}

pub fn copy_text(text: &str) {
    let Some(_open) = Open::new() else { return };
    unsafe {
        let _ = EmptyClipboard();
    }
    let w: Vec<u8> = wide(text).iter().flat_map(|u| u.to_le_bytes()).collect();
    put(CF_UNICODETEXT.0 as u32, &w);
}

#[allow(dead_code)]
pub fn is_image_path(p: &Path) -> bool {
    kind_of(p) == Some(Kind::Image)
}
