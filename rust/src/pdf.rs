//! PDF tools: pages to images (Windows' built-in PDF renderer), compress and merge (lopdf),
//! and a small writer that puts JPEG pictures into a PDF.

use std::path::{Path, PathBuf};

use image::{DynamicImage, GenericImageView};
use lopdf::{Document, Object, ObjectId};

use crate::formats::{output_path, plural, stem};
use crate::settings::PdfOptions;
#[cfg(windows)]
use crate::wic;

pub type Result<T> = std::result::Result<T, String>;

// ---------------------------------------------------------------- writing pictures into a PDF

pub struct PdfImage {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub gray: bool,
}

impl PdfImage {
    pub fn from_jpeg(jpeg: Vec<u8>, img: &DynamicImage) -> Self {
        let (width, height) = img.dimensions();
        Self { jpeg, width, height, gray: matches!(img, DynamicImage::ImageLuma8(_)) }
    }
}

/// One page per picture, sized for 150 dpi.
pub fn images_to_pdf(pages: &[PdfImage]) -> Vec<u8> {
    let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets: Vec<usize> = vec![];
    let n = pages.len();
    // 1 = catalog, 2 = pages, then (page, content, image) per picture
    let page_id = |i: usize| 3 + i * 3;
    let obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    obj(&mut out, &mut offsets, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", page_id(i))).collect();
    obj(&mut out, &mut offsets, format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), n).as_bytes());
    for (i, p) in pages.iter().enumerate() {
        let (w, h) = (p.width as f64 * 72.0 / 150.0, p.height as f64 * 72.0 / 150.0);
        let pid = page_id(i);
        obj(
            &mut out,
            &mut offsets,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Contents {} 0 R /Resources << /XObject << /Im0 {} 0 R >> >> >>",
                pid + 1,
                pid + 2
            )
            .as_bytes(),
        );
        let content = format!("q {w:.2} 0 0 {h:.2} 0 0 cm /Im0 Do Q");
        obj(&mut out, &mut offsets, format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).as_bytes());
        let mut body = format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /{} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            p.width,
            p.height,
            if p.gray { "DeviceGray" } else { "DeviceRGB" },
            p.jpeg.len()
        )
        .into_bytes();
        body.extend_from_slice(&p.jpeg);
        body.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, &body);
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());
    out
}

// ---------------------------------------------------------------- pages to pictures

/// Render every page to PNG/JPG. Returns (first page file, note).
#[cfg(windows)]
pub fn to_images(src: &Path, out_dir: Option<&Path>, opts: &PdfOptions, name: Option<&str>, progress: &dyn Fn(f32)) -> Result<(PathBuf, String)> {
    let ext = if opts.fmt == "jpg" { "jpg" } else { "png" };
    let base = name.map(str::to_string).unwrap_or_else(|| stem(src));
    let mut first: Option<PathBuf> = None;
    let mut count = 0;
    wic::render_pdf(src, opts.dpi.clamp(36, 600) as f64, &mut |i, n, img| {
        let digits = n.to_string().len();
        let page_name = if n > 1 { format!("{base}_p{:0digits$}", i + 1) } else { base.clone() };
        let out = output_path(src, ext, out_dir, "", Some(&page_name));
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let data = if ext == "jpg" {
            let rgb = DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(img).to_rgb8());
            let mut buf = Vec::new();
            let mut enc = jpeg_encoder::Encoder::new(&mut buf, opts.quality.clamp(1, 100) as u8);
            enc.set_progressive(true);
            enc.set_optimized_huffman_tables(true);
            let (w, h) = rgb.dimensions();
            enc.encode(rgb.as_bytes(), w as u16, h as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
            buf
        } else {
            let mut buf = std::io::Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(img).write_to(&mut buf, image::ImageFormat::Png).map_err(|e| e.to_string())?;
            buf.into_inner()
        };
        std::fs::write(&out, data).map_err(|e| e.to_string())?;
        if first.is_none() {
            first = Some(out);
        }
        count = n;
        progress((i + 1) as f32 / n as f32);
        Ok(())
    })?;
    let first = first.ok_or("This PDF has no pages.")?;
    Ok((first, format!("{count} page{} → {} at {} dpi", plural(count), ext.to_uppercase(), opts.dpi)))
}

// ---------------------------------------------------------------- compress

fn load(src: &Path) -> Result<Document> {
    let doc = Document::load(src).map_err(|e| format!("Can't open this PDF: {e}"))?;
    if doc.is_encrypted() {
        return Err("This PDF is password-protected.".into());
    }
    Ok(doc)
}

/// Number of pages (archive compression checks the compressed copy still has them all).
pub fn page_count(src: &Path) -> Result<usize> {
    Ok(load(src)?.get_pages().len())
}

fn name_of(o: Option<&Object>) -> Option<Vec<u8>> {
    match o {
        Some(Object::Name(n)) => Some(n.clone()),
        Some(Object::Array(a)) if a.len() == 1 => name_of(a.first()),
        _ => None,
    }
}

/// Colour components of an image's colour space (1 = gray, 3 = RGB), or None for anything else.
fn components(doc: &Document, cs: Option<&Object>) -> Option<u8> {
    let cs = cs?;
    let cs = match cs {
        Object::Reference(id) => doc.get_object(*id).ok()?,
        o => o,
    };
    match cs {
        Object::Name(n) if n == b"DeviceRGB" => Some(3),
        Object::Name(n) if n == b"DeviceGray" => Some(1),
        Object::Array(a) if a.len() == 2 && matches!(&a[0], Object::Name(n) if n == b"ICCBased") => {
            let s = match &a[1] {
                Object::Reference(id) => doc.get_object(*id).ok()?.as_stream().ok()?,
                _ => return None,
            };
            match s.dict.get(b"N").ok()?.as_i64().ok()? {
                1 => Some(1),
                3 => Some(3),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A re-encoded picture stream.
enum Redone {
    Jpeg(Vec<u8>, u32, u32),
    /// black-and-white scan page: 1 bit per pixel, CCITT Group 4 (what fax machines and scanners use)
    Fax(Vec<u8>, u32, u32),
}

/// Is this grey picture really black and white (a scanned text page)? Returns it thresholded (true = white).
fn as_bilevel(img: &image::GrayImage) -> Option<Vec<bool>> {
    let mut hist = [0u64; 256];
    for p in img.pixels() {
        hist[p.0[0] as usize] += 1;
    }
    let n = (img.width() as u64 * img.height() as u64).max(1);
    let extremes: u64 = hist[..70].iter().sum::<u64>() + hist[186..].iter().sum::<u64>();
    if (extremes as f64) < n as f64 * 0.96 {
        return None; // shades of grey: photos, shaded drawings
    }
    // Otsu's threshold
    let total: f64 = hist.iter().enumerate().map(|(i, c)| i as f64 * *c as f64).sum();
    let (mut sum_b, mut w_b, mut best, mut thr) = (0f64, 0f64, 0f64, 128usize);
    for (t, c) in hist.iter().enumerate() {
        w_b += *c as f64;
        if w_b == 0.0 {
            continue;
        }
        let w_f = n as f64 - w_b;
        if w_f == 0.0 {
            break;
        }
        sum_b += t as f64 * *c as f64;
        let (m_b, m_f) = (sum_b / w_b, (total - sum_b) / w_f);
        let between = w_b * w_f * (m_b - m_f).powi(2);
        if between > best {
            best = between;
            thr = t;
        }
    }
    let dark: u64 = hist[..=thr].iter().sum();
    let frac = dark as f64 / n as f64;
    if !(0.002..=0.45).contains(&frac) {
        return None; // blank, or mostly black: not a text page
    }
    Some(img.pixels().map(|p| p.0[0] as usize > thr).collect())
}

/// CCITT Group 4 of a black-and-white picture (true = white), checked by decoding it again.
fn fax_g4(white: &[bool], w: u32, h: u32) -> Option<Vec<u8>> {
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        return None;
    }
    let mut enc = fax::encoder::Encoder::new(fax::VecWriter::new());
    for row in white.chunks(w as usize) {
        enc.encode_line(row.iter().map(|&wh| if wh { fax::Color::White } else { fax::Color::Black }), w as u16).ok()?;
    }
    let data = enc.finish().ok()?.finish();
    let mut lines = 0u32;
    fax::decoder::decode_g4(data.iter().copied(), w as u16, Some(h as u16), |_| lines += 1)?;
    (lines == h).then_some(data)
}

/// Re-encode one picture stream, if that makes it smaller.
fn recompress(doc: &Document, id: ObjectId, opts: &PdfOptions) -> Option<Redone> {
    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
    let d = &stream.dict;
    if name_of(d.get(b"Subtype").ok()).as_deref() != Some(b"Image") {
        return None;
    }
    if d.has(b"SMask") || d.has(b"Mask") || d.has(b"Decode") || d.get(b"ImageMask").and_then(|o| o.as_bool()).unwrap_or(false) {
        return None; // transparency, masks, inverted pictures: leave as they are
    }
    let ncomp = components(doc, d.get(b"ColorSpace").ok())?;
    let w = d.get(b"Width").ok()?.as_i64().ok()? as u32;
    let h = d.get(b"Height").ok()?.as_i64().ok()? as u32;
    let filter = name_of(d.get(b"Filter").ok());
    let img: DynamicImage = match filter.as_deref() {
        Some(b"DCTDecode") => image::load_from_memory_with_format(&stream.content, image::ImageFormat::Jpeg).ok()?,
        Some(b"FlateDecode") | None => {
            if d.get(b"BitsPerComponent").ok()?.as_i64().ok()? != 8 {
                return None;
            }
            let raw = stream.decompressed_content().unwrap_or_else(|_| stream.content.clone());
            let need = (w * h * ncomp as u32) as usize;
            if raw.len() < need {
                return None;
            }
            if ncomp == 1 {
                DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, raw[..need].to_vec())?)
            } else {
                DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, raw[..need].to_vec())?)
            }
        }
        _ => return None,
    };
    if w < 16 || h < 16 {
        return None;
    }
    if opts.bilevel {
        // a colour scan of a black-and-white page counts too, as long as it has no real colour
        let grey_enough = ncomp == 1
            || img
                .to_rgb8()
                .pixels()
                .filter(|p| {
                    let [r, g, b] = p.0;
                    r.max(g).max(b) - r.min(g).min(b) > 40
                })
                .count()
                < (w as usize * h as usize) / 200;
        if grey_enough {
            if let Some(bits) = as_bilevel(&img.to_luma8()) {
                if let Some(g4) = fax_g4(&bits, w, h) {
                    if g4.len() < stream.content.len() {
                        return Some(Redone::Fax(g4, w, h));
                    }
                }
            }
        }
    }
    let mut img = if ncomp == 1 { DynamicImage::ImageLuma8(img.to_luma8()) } else { DynamicImage::ImageRgb8(img.to_rgb8()) };
    let max = opts.max_px.max(64) as u32;
    if img.width().max(img.height()) > max {
        let f = max as f64 / img.width().max(img.height()) as f64;
        img = crate::images::resize_exact(&img, (img.width() as f64 * f).round() as u32, (img.height() as f64 * f).round() as u32);
    }
    let (nw, nh) = img.dimensions();
    let mut buf = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut buf, opts.quality.clamp(1, 100) as u8);
    enc.set_optimized_huffman_tables(true);
    let ct = if ncomp == 1 { jpeg_encoder::ColorType::Luma } else { jpeg_encoder::ColorType::Rgb };
    enc.encode(img.as_bytes(), nw as u16, nh as u16, ct).ok()?;
    (buf.len() < stream.content.len()).then_some(Redone::Jpeg(buf, nw, nh))
}

/// Shrink a PDF by re-compressing its pictures and packing its objects.
pub fn compress(src: &Path, out_dir: Option<&Path>, opts: &PdfOptions, name: Option<&str>) -> Result<(PathBuf, String)> {
    let mut doc = load(src)?;
    let ids: Vec<ObjectId> = doc.objects.iter().filter(|(_, o)| matches!(o, Object::Stream(_))).map(|(id, _)| *id).collect();
    let (mut redone, mut bilevel) = (0, 0);
    for id in ids {
        match recompress(&doc, id, opts) {
            Some(Redone::Jpeg(jpeg, w, h)) => {
                if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
                    s.dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
                    s.dict.set("Width", w as i64);
                    s.dict.set("Height", h as i64);
                    s.dict.set("BitsPerComponent", 8);
                    s.dict.remove(b"DecodeParms");
                    s.set_content(jpeg);
                    s.allows_compression = false;
                    redone += 1;
                }
            }
            Some(Redone::Fax(g4, w, h)) => {
                if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
                    s.dict.set("Filter", Object::Name(b"CCITTFaxDecode".to_vec()));
                    s.dict.set("Width", w as i64);
                    s.dict.set("Height", h as i64);
                    s.dict.set("BitsPerComponent", 1);
                    s.dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
                    let mut parms = lopdf::Dictionary::new();
                    parms.set("K", -1);
                    parms.set("Columns", w as i64);
                    parms.set("Rows", h as i64);
                    s.dict.set("DecodeParms", Object::Dictionary(parms));
                    s.set_content(g4);
                    s.allows_compression = false;
                    redone += 1;
                    bilevel += 1;
                }
            }
            None => {}
        }
    }
    doc.compress();
    doc.delete_zero_length_streams();
    doc.prune_objects();
    doc.renumber_objects();
    let mut data = Vec::new();
    doc.save_modern(&mut data).map_err(|e| format!("Couldn't write the PDF: {e}"))?;
    let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    if data.len() as u64 >= size {
        return Ok((src.to_path_buf(), "already compact - kept original".into()));
    }
    let out = output_path(src, "pdf", out_dir, "_compressed", name);
    if let Some(p) = out.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    std::fs::write(&out, data).map_err(|e| e.to_string())?;
    let bw = if bilevel > 0 { format!(", {bilevel} black-and-white scan{} to 1-bit", plural(bilevel)) } else { String::new() };
    Ok((out, format!("{redone} picture{} recompressed{bw}", plural(redone))))
}

// ---------------------------------------------------------------- merge

fn inherited(doc: &Document, page: ObjectId, key: &[u8]) -> Option<Object> {
    let mut cur = page;
    for _ in 0..64 {
        let node = doc.get_dictionary(cur).ok()?;
        if let Ok(v) = node.get(key) {
            if !matches!(v, Object::Null) {
                return Some(v.clone());
            }
        }
        cur = node.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

/// Join PDFs into one, in list order.
pub fn merge(srcs: &[PathBuf], out_dir: Option<&Path>, name: Option<&str>) -> Result<(PathBuf, String)> {
    if srcs.len() < 2 {
        return Err("Add at least two PDFs to merge.".into());
    }
    let mut merged = Document::with_version("1.5");
    let pages_id = merged.new_object_id();
    let mut kids: Vec<Object> = vec![];
    let mut max_id = merged.max_id + 1;
    for s in srcs {
        let mut doc = load(s).map_err(|e| format!("Can't read {}: {e}", crate::formats::file_name(s)))?;
        // pages carry their inherited attributes, so they survive leaving their old page tree
        for pid in doc.get_pages().into_values() {
            let mut page = doc.get_dictionary(pid).map_err(|e| e.to_string())?.clone();
            for key in ["MediaBox", "CropBox", "Resources", "Rotate"] {
                if !page.has(key.as_bytes()) {
                    if let Some(v) = inherited(&doc, pid, key.as_bytes()) {
                        page.set(key, v);
                    }
                }
            }
            doc.objects.insert(pid, Object::Dictionary(page));
        }
        doc.renumber_objects_with(max_id);
        // lopdf doesn't always update max_id when renumbering: use the real highest number,
        // or the next file's objects would overwrite some of this one's
        max_id = doc.objects.keys().map(|k| k.0).max().unwrap_or(max_id).max(doc.max_id) + 1;
        let order: Vec<ObjectId> = doc.get_pages().into_values().collect();
        for (id, obj) in doc.objects.into_iter() {
            match obj.type_name().unwrap_or(b"") {
                b"Catalog" | b"Pages" | b"Outlines" | b"Outline" => {}
                b"Page" => {
                    if let Object::Dictionary(mut d) = obj {
                        d.set("Parent", pages_id);
                        merged.objects.insert(id, Object::Dictionary(d));
                    }
                }
                _ => {
                    merged.objects.insert(id, obj);
                }
            }
        }
        kids.extend(order.into_iter().map(Object::Reference));
    }
    let count = kids.len();
    merged.objects.insert(
        pages_id,
        Object::Dictionary(lopdf::dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count as i64 }),
    );
    let catalog = merged.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    merged.trailer.set("Root", catalog);
    merged.max_id = merged.objects.keys().map(|k| k.0).max().unwrap_or(1);
    merged.prune_objects();
    merged.renumber_objects();
    merged.compress();
    let first = &srcs[0];
    let folder = out_dir.map(Path::to_path_buf).unwrap_or_else(|| first.parent().unwrap_or(Path::new(".")).to_path_buf());
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let out = output_path(&folder.join("Merged.pdf"), "pdf", Some(&folder), "", name);
    let mut data = Vec::new();
    merged.save_modern(&mut data).map_err(|e| format!("Couldn't write the PDF: {e}"))?;
    std::fs::write(&out, data).map_err(|e| e.to_string())?;
    Ok((out, format!("{} PDFs merged, {count} pages", srcs.len())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanned_text_page_becomes_1bit() {
        // a grey "scan" of a text page: dark word blocks on off-white paper, with scanner noise, saved as JPEG
        let (w, h) = (1240u32, 1754u32);
        let page = image::GrayImage::from_fn(w, h, |x, y| {
            let line = y > 120 && y < h - 120 && (y - 120) % 46 < 20;
            let word = x > 100 && x < w - 100 && (x / 9 + y / 46) % 11 != 0 && (x / 3) % 4 != 0;
            let noise = (fastrand::u8(..) % 14) as i16 - 7;
            image::Luma([((if line && word { 25i16 } else { 238 }) + noise).clamp(0, 255) as u8])
        });
        let img = DynamicImage::ImageLuma8(page.clone());
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 92).encode(page.as_raw(), w as u16, h as u16, jpeg_encoder::ColorType::Luma).unwrap();
        let dir = std::env::temp_dir().join(format!("fc-bilevel-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("scan.pdf");
        std::fs::write(&src, images_to_pdf(&[PdfImage::from_jpeg(jpg.clone(), &img)])).unwrap();
        let opts = PdfOptions { fmt: "compress".into(), dpi: 150, quality: 80, max_px: 3000, bilevel: true };
        let (out, note) = compress(&src, Some(&dir), &opts, Some("small")).unwrap();
        assert!(note.contains("1-bit"), "{note}");
        let (a, b) = (std::fs::metadata(&src).unwrap().len(), std::fs::metadata(&out).unwrap().len());
        assert!(b * 4 < a, "{a} -> {b}");
        // the stored picture decodes to the same page, thresholded
        let doc = Document::load(&out).unwrap();
        let s = doc.objects.values().find_map(|o| match o {
            Object::Stream(s) if s.dict.get(b"Filter").ok().and_then(|f| f.as_name().ok()) == Some(b"CCITTFaxDecode") => Some(s.clone()),
            _ => None,
        });
        let s = s.expect("a CCITT picture");
        let mut rows: Vec<Vec<u16>> = vec![];
        fax::decoder::decode_g4(s.content.iter().copied(), w as u16, Some(h as u16), |t| rows.push(t.to_vec())).unwrap();
        assert_eq!(rows.len(), h as usize);
        let mut same = 0u64;
        for (y, tr) in rows.iter().enumerate() {
            let line: Vec<bool> = fax::decoder::pels(tr, w as u16).map(|c| c == fax::Color::White).collect();
            for (x, white) in line.iter().enumerate() {
                if *white == (page.get_pixel(x as u32, y as u32).0[0] > 128) {
                    same += 1;
                }
            }
        }
        assert!(same as f64 > w as f64 * h as f64 * 0.995, "{same}");
        // photos stay JPEG
        assert!(as_bilevel(&image::GrayImage::from_fn(400, 300, |x, y| image::Luma([((x + y) % 256) as u8]))).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn writer_makes_loadable_pdf() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(300, 200, image::Rgb([200, 30, 30])));
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 80).encode(img.as_bytes(), 300, 200, jpeg_encoder::ColorType::Rgb).unwrap();
        let pdf = images_to_pdf(&[PdfImage::from_jpeg(jpg.clone(), &img), PdfImage::from_jpeg(jpg, &img)]);
        let doc = Document::load_mem(&pdf).unwrap();
        assert_eq!(doc.get_pages().len(), 2);
    }

    #[test]
    fn merge_two() {
        let dir = std::env::temp_dir().join(format!("fc-merge-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(100, 100, image::Rgb([0, 90, 200])));
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 80).encode(img.as_bytes(), 100, 100, jpeg_encoder::ColorType::Rgb).unwrap();
        let a = dir.join("a.pdf");
        let b = dir.join("b.pdf");
        std::fs::write(&a, images_to_pdf(&[PdfImage::from_jpeg(jpg.clone(), &img)])).unwrap();
        std::fs::write(&b, images_to_pdf(&[PdfImage::from_jpeg(jpg.clone(), &img), PdfImage::from_jpeg(jpg.clone(), &img)])).unwrap();
        let c = dir.join("c.pdf");
        std::fs::write(&c, images_to_pdf(&[PdfImage::from_jpeg(jpg.clone(), &img), PdfImage::from_jpeg(jpg.clone(), &img), PdfImage::from_jpeg(jpg.clone(), &img)])).unwrap();
        let (out, _) = merge(&[c, a, b], None, None).unwrap();
        let doc = Document::load(&out).unwrap();
        assert_eq!(doc.get_pages().len(), 6);
        // every page still has its picture
        for pid in doc.get_pages().into_values() {
            assert_eq!(doc.get_page_images(pid).unwrap().len(), 1);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
