//! Photos inside ZIP files, for archive compression: the ZIP is rebuilt with its JPEG photos and PNG/BMP/TIFF
//! pictures compressed the same way as loose files (AVIF or JPEG XL, lossless WebP), and every other entry
//! copied across byte for byte (no unpacking and repacking). The new ZIP is read back in full (every entry's
//! checksum) before it replaces the old one. Password-protected ZIPs are left alone.

use std::io::{Read, Write};
use std::path::Path;

use crate::formats::ext_lower;
use crate::images::{self, ArchiveImageError};
use crate::jxl;
use crate::settings::ArchiveOptions;

const PHOTO: &[&str] = &["jpg", "jpeg", "jfif"];
const GRAPHIC: &[&str] = &["png", "bmp", "tif", "tiff"];
/// pictures bigger than this stay as they are (memory)
const MAX_ENTRY: u64 = 200 * 1024 * 1024;

fn entry_ext(name: &str) -> String {
    ext_lower(Path::new(name))
}

fn is_picture(name: &str, size: u64) -> bool {
    let e = entry_ext(name);
    (PHOTO.contains(&e.as_str()) || GRAPHIC.contains(&e.as_str())) && (64 * 1024..=MAX_ENTRY).contains(&size)
}

/// What's inside: (pictures that could shrink, their bytes, all bytes uncompressed). Reads only the index.
pub fn inspect(src: &Path) -> Result<(usize, u64, u64), String> {
    let f = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).map_err(|e| format!("not a readable ZIP ({e})"))?;
    let (mut n, mut pic, mut total) = (0, 0, 0);
    for i in 0..z.len() {
        let e = z.by_index_raw(i).map_err(|e| e.to_string())?;
        if e.encrypted() {
            return Err("password-protected ZIP".into());
        }
        total += e.size();
        if !e.is_dir() && is_picture(e.name(), e.size()) {
            n += 1;
            pic += e.size();
        }
    }
    Ok((n, pic, total))
}

/// Compress one picture held in memory; Some((new bytes, new extension)) when it's worth replacing.
fn shrink(name: &str, data: &[u8], o: &ArchiveOptions) -> Option<(Vec<u8>, &'static str)> {
    let ext = entry_ext(name);
    let dir = std::env::temp_dir().join(format!("fc-zip-{}", fastrand::u64(..)));
    std::fs::create_dir_all(&dir).ok()?;
    let src = dir.join(format!("picture.{ext}"));
    let r = (|| {
        std::fs::write(&src, data).ok()?;
        let photo = PHOTO.contains(&ext.as_str());
        if photo && o.photo_format != "avif" && jxl::available() {
            let lossless = o.photo_format == "jxl_lossless";
            images::jxl_photo_check(&src, lossless).ok()?;
            let out = dir.join("picture.jxl");
            if lossless { jxl::encode_lossless(&src, &out) } else { jxl::encode_lossy(&src, &out, o.photo_quality) }.ok()?;
            return Some((std::fs::read(&out).ok()?, "jxl"));
        }
        match images::archive_encode(&src, o.photo_quality) {
            Ok((bytes, ext)) => Some((bytes, ext)),
            Err(ArchiveImageError::Keep(_) | ArchiveImageError::Failed(_)) => None,
        }
    })();
    let _ = std::fs::remove_dir_all(&dir);
    let (bytes, new_ext) = r?;
    let keep = 100 - o.min_saving.clamp(0, 90);
    ((bytes.len() as u64) * 100 <= data.len() as u64 * keep as u64).then_some((bytes, new_ext))
}

/// Rebuild `src` as `out` with its pictures compressed. Returns (pictures compressed, bytes saved inside).
pub fn recompress(src: &Path, out: &Path, o: &ArchiveOptions, cancelled: &dyn Fn() -> bool) -> Result<(usize, u64), ArchiveImageError> {
    use ArchiveImageError::{Failed, Keep};
    let f = std::fs::File::open(src).map_err(|e| Failed(e.to_string()))?;
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).map_err(|e| Failed(format!("not a readable ZIP ({e})")))?;
    let names: std::collections::HashSet<String> = (0..z.len()).filter_map(|i| z.by_index_raw(i).ok().map(|e| e.name().to_lowercase())).collect();
    let w = std::fs::File::create(out).map_err(|e| Failed(format!("couldn't write the new ZIP: {e}")))?;
    let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(w));
    let (mut done, mut saved) = (0usize, 0u64);
    let res = (|| -> Result<(), ArchiveImageError> {
        for i in 0..z.len() {
            if cancelled() {
                return Err(Failed("cancelled".into()));
            }
            let (name, size, encrypted, dir) = {
                let e = z.by_index_raw(i).map_err(|e| Failed(e.to_string()))?;
                (e.name().to_string(), e.size(), e.encrypted(), e.is_dir())
            };
            if encrypted {
                return Err(Keep("password-protected ZIP".into()));
            }
            if !dir && is_picture(&name, size) {
                let mut data = Vec::with_capacity(size as usize);
                let modified = {
                    let mut e = z.by_index(i).map_err(|e| Failed(e.to_string()))?;
                    e.read_to_end(&mut data).map_err(|e| Failed(format!("{name}: {e}")))?;
                    e.last_modified()
                };
                if let Some((bytes, new_ext)) = shrink(&name, &data, o) {
                    let stem = &name[..name.len() - entry_ext(&name).len() - 1];
                    let new_name = format!("{stem}.{new_ext}");
                    if !names.contains(&new_name.to_lowercase()) {
                        let mut opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(bytes.len() as u64 > u32::MAX as u64);
                        if let Some(m) = modified {
                            opts = opts.last_modified_time(m);
                        }
                        zw.start_file(new_name, opts).map_err(|e| Failed(e.to_string()))?;
                        zw.write_all(&bytes).map_err(|e| Failed(e.to_string()))?;
                        done += 1;
                        saved += size.saturating_sub(bytes.len() as u64);
                        continue;
                    }
                }
            }
            // everything else goes across as it is, still compressed
            let e = z.by_index_raw(i).map_err(|e| Failed(e.to_string()))?;
            zw.raw_copy_file(e).map_err(|e| Failed(format!("{name}: {e}")))?;
        }
        Ok(())
    })();
    let fin = zw.finish().map_err(|e| Failed(e.to_string())).and_then(|mut w| w.flush().map_err(|e| Failed(e.to_string())));
    if let Err(e) = res.and(fin.map(|_| ())) {
        let _ = std::fs::remove_file(out);
        return Err(e);
    }
    if done == 0 {
        let _ = std::fs::remove_file(out);
        return Err(Keep("no photo inside got noticeably smaller".into()));
    }
    // read the new ZIP back in full: every entry's checksum, and the same number of entries
    let check = (|| -> Result<(), String> {
        let mut nz = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(out).map_err(|e| e.to_string())?)).map_err(|e| e.to_string())?;
        if nz.len() != z.len() {
            return Err(format!("the new ZIP has {} entries instead of {}", nz.len(), z.len()));
        }
        let mut sink = vec![0u8; 1 << 16];
        for i in 0..nz.len() {
            let mut e = nz.by_index(i).map_err(|e| e.to_string())?;
            while e.read(&mut sink).map_err(|err| format!("{}: {err}", e.name()))? > 0 {}
        }
        Ok(())
    })();
    if let Err(e) = check {
        let _ = std::fs::remove_file(out);
        return Err(Failed(format!("check failed: {e}")));
    }
    Ok((done, saved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilds_a_zip() {
        let dir = std::env::temp_dir().join(format!("fc-zip-test-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("photos.zip");
        let shot = image::RgbImage::from_fn(900, 700, |x, y| if (x / 30 + y / 20) % 5 == 0 { image::Rgb([20, 20, 20]) } else { image::Rgb([240, 240, 245]) });
        let mut png = vec![];
        image::DynamicImage::ImageRgb8(shot.clone()).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Bmp).unwrap();
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&src).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            zw.start_file("trip/screen.bmp", o).unwrap();
            zw.write_all(&png).unwrap();
            zw.start_file("trip/notes.txt", o).unwrap();
            zw.write_all(b"hello").unwrap();
            zw.add_directory("empty/", o).unwrap();
            zw.finish().unwrap();
        }
        let (n, _, _) = inspect(&src).unwrap();
        assert_eq!(n, 1);
        let out = dir.join("new.zip");
        let (done, saved) = recompress(&src, &out, &ArchiveOptions::default(), &|| false).unwrap();
        assert_eq!(done, 1);
        assert!(saved > 0);
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let names: Vec<String> = (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect();
        assert_eq!(names, vec!["trip/screen.webp", "trip/notes.txt", "empty/"]);
        let mut webp = vec![];
        z.by_name("trip/screen.webp").unwrap().read_to_end(&mut webp).unwrap();
        assert_eq!(image::load_from_memory(&webp).unwrap().to_rgb8().as_raw(), shot.as_raw(), "lossless");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
