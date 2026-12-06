//! Image conversion and compression: decode, optional edits, resize, watermark, encode.
//! Decoding uses the `image` crate, with Windows' own codecs (WIC) as a fallback for HEIC, AVIF and the like.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use fast_image_resize as fr;
use image::{
    AnimationDecoder, DynamicImage, GenericImageView, GrayAlphaImage, GrayImage, ImageDecoder, ImageReader, Rgb,
    RgbImage, Rgba, RgbaImage,
};

use crate::formats::{ext_lower, human_size, output_path};
use crate::settings::ImageOptions;
use crate::pdf;
#[cfg(windows)]
use crate::wic;

pub type Result<T> = std::result::Result<T, String>;

pub const ANIMATABLE: &[&str] = &["gif", "webp", "png"];
const LOSSY: &[&str] = &["jpg", "webp", "avif", "heic", "pdf"];
const MIN_QUALITY: i64 = 35; // below this, shrinking the image looks better than crushing quality
const MAX_PIXELS: u64 = 400_000_000; // allow big photos/scans, still stop absurd ones

/// Source extension -> format key, used when "same format" is chosen.
fn same_format(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "jpg" | "jpeg" | "jfif" | "jpe" => "jpg",
        "png" | "apng" => "png",
        "webp" => "webp",
        "avif" => "avif",
        "heic" | "heif" => "heic",
        "gif" => "gif",
        "bmp" | "dib" => "bmp",
        "tif" | "tiff" => "tiff",
        "ico" => "ico",
        _ => return None,
    })
}

// ---------------------------------------------------------------- edits

/// Optional per-picture edits. Nothing happens unless you set one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageEdit {
    pub rotate: u32, // clockwise: 0, 90, 180, 270
    pub flip_h: bool,
    pub flip_v: bool,
    pub crop: Option<[f64; 4]>, // x0, y0, x1, y1 as fractions of the rotated/flipped picture
}

impl ImageEdit {
    pub fn active(&self) -> bool {
        self.rotate != 0 || self.flip_h || self.flip_v || self.crop.is_some()
    }

    pub fn describe(&self) -> String {
        let mut parts = vec![];
        if self.crop.is_some() {
            parts.push("✂ cropped".to_string());
        }
        if self.rotate != 0 {
            parts.push(format!("↻ {}°", self.rotate));
        }
        if self.flip_h || self.flip_v {
            parts.push("⇋ flipped".to_string());
        }
        parts.join("  ")
    }
}

pub fn apply_edit(img: DynamicImage, edit: Option<&ImageEdit>) -> DynamicImage {
    let Some(e) = edit.filter(|e| e.active()) else { return img };
    let mut img = match e.rotate {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    };
    if e.flip_h {
        img = img.fliph();
    }
    if e.flip_v {
        img = img.flipv();
    }
    if let Some([x0, y0, x1, y1]) = e.crop {
        let (w, h) = (img.width() as f64, img.height() as f64);
        let bx0 = (x0 * w).round().max(0.0) as u32;
        let by0 = (y0 * h).round().max(0.0) as u32;
        let bx1 = ((x1 * w).round() as u32).min(img.width());
        let by1 = ((y1 * h).round() as u32).min(img.height());
        if bx1 > bx0 && by1 > by0 {
            img = img.crop_imm(bx0, by0, bx1 - bx0, by1 - by0);
        }
    }
    img
}

// ---------------------------------------------------------------- loading

pub struct Frame {
    pub img: RgbaImage,
    pub delay_ms: u32,
}

pub struct Loaded {
    pub img: DynamicImage, // first frame, upright, 8-bit
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>, // TIFF bytes (no "Exif\0\0" prefix), orientation reset to 1
    pub frames: Option<Vec<Frame>>, // Some when animated (2+ frames)
}

fn strip_exif_prefix(mut v: Vec<u8>) -> Vec<u8> {
    if v.starts_with(b"Exif\0\0") {
        v.drain(..6);
    }
    v
}

/// Set the EXIF orientation tag to 1 (upright), since the pixels have been turned already.
pub(crate) fn exif_reset_orientation(exif: &mut [u8]) {
    if exif.len() < 8 {
        return;
    }
    let le = match &exif[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let rd16 = |b: &[u8], o: usize| -> Option<u16> {
        let s = b.get(o..o + 2)?;
        Some(if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) })
    };
    let rd32 = |b: &[u8], o: usize| -> Option<u32> {
        let s = b.get(o..o + 4)?;
        Some(if le { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) })
    };
    let Some(ifd) = rd32(exif, 4) else { return };
    let ifd = ifd as usize;
    let Some(n) = rd16(exif, ifd) else { return };
    for i in 0..n as usize {
        let e = ifd + 2 + i * 12;
        if rd16(exif, e) == Some(0x0112) && rd16(exif, e + 2) == Some(3) {
            if let Some(v) = exif.get_mut(e + 8..e + 10) {
                v.copy_from_slice(&if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() });
            }
            return;
        }
    }
}

/// 16-bit / float images -> 8-bit so every encoder accepts them.
pub fn normalise_depth(img: DynamicImage) -> DynamicImage {
    match img {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLumaA8(_) | DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => img,
        DynamicImage::ImageLuma16(_) => DynamicImage::ImageLuma8(img.to_luma8()),
        DynamicImage::ImageLumaA16(_) => DynamicImage::ImageLumaA8(img.to_luma_alpha8()),
        DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgb32F(_) => DynamicImage::ImageRgb8(img.to_rgb8()),
        _ => DynamicImage::ImageRgba8(img.to_rgba8()),
    }
}

fn frames_of<'a>(dec: impl AnimationDecoder<'a>) -> Result<Vec<Frame>> {
    let mut out = vec![];
    for f in dec.into_frames() {
        let f = f.map_err(|e| e.to_string())?;
        let (n, d) = f.delay().numer_denom_ms();
        let ms = if d == 0 { 100 } else { n / d };
        out.push(Frame { delay_ms: if ms == 0 { 100 } else { ms }, img: f.into_buffer() });
        if out.len() > 5000 {
            return Err("Too many frames in this animation.".into());
        }
    }
    Ok(out)
}

fn try_frames(data: &[u8], format: image::ImageFormat) -> Option<Vec<Frame>> {
    use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
    let frames = match format {
        image::ImageFormat::Gif => frames_of(GifDecoder::new(Cursor::new(data)).ok()?).ok()?,
        image::ImageFormat::Png => {
            let d = PngDecoder::new(Cursor::new(data)).ok()?;
            if !d.is_apng().ok()? {
                return None;
            }
            frames_of(d.apng().ok()?).ok()?
        }
        image::ImageFormat::WebP => {
            let d = WebPDecoder::new(Cursor::new(data)).ok()?;
            if !d.has_animation() {
                return None;
            }
            frames_of(d).ok()?
        }
        _ => return None,
    };
    (frames.len() > 1).then_some(frames)
}

pub fn decode_bytes(data: &[u8], want_frames: bool) -> Result<Loaded> {
    let reader = ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
    let format = reader.format().ok_or("unknown image format")?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PIXELS * 4);
    let mut reader = reader;
    reader.limits(limits);
    let mut dec = reader.into_decoder().map_err(|e| e.to_string())?;
    let (w, h) = dec.dimensions();
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err("This image is too large.".into());
    }
    let icc = dec.icc_profile().ok().flatten();
    let exif = dec.exif_metadata().ok().flatten().map(strip_exif_prefix);
    let orientation = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    let frames = if want_frames { try_frames(data, format) } else { None };
    let exif = exif.map(|mut e| {
        exif_reset_orientation(&mut e);
        e
    });
    Ok(Loaded { img: normalise_depth(img), icc, exif, frames })
}

pub fn open(src: &Path, want_frames: bool) -> Result<Loaded> {
    let data = std::fs::read(src).map_err(|e| format!("Can't open image: {e}"))?;
    match decode_bytes(&data, want_frames) {
        Ok(l) => Ok(l),
        #[cfg(windows)]
        Err(first) => match wic::decode(src) {
            Ok(img) => Ok(Loaded { img: DynamicImage::ImageRgba8(img), icc: None, exif: None, frames: None }),
            Err(_) => {
                let ext = ext_lower(src);
                if matches!(ext.as_str(), "heic" | "heif" | "avif") {
                    Err(format!(
                        "Can't open this {} file. Install Microsoft's free “{}” from the Microsoft Store, then try again.",
                        ext.to_uppercase(),
                        if ext == "avif" { "AV1 Video Extension" } else { "HEIF Image Extensions" }
                    ))
                } else {
                    Err(format!("Can't open image: {first}"))
                }
            }
        },
        #[cfg(target_os = "macos")]
        Err(first) => crate::macos::decode_image(src).map_err(|_| format!("Can't open image: {first}")),
    }
}

/// Open a path or encoded bytes as an upright RGBA image (for previews).
pub fn load_for_display_path(src: &Path) -> Result<RgbaImage> {
    Ok(open(src, false)?.img.to_rgba8())
}

pub fn load_for_display_bytes(data: &[u8]) -> Result<RgbaImage> {
    match decode_bytes(data, false) {
        Ok(l) => Ok(l.img.to_rgba8()),
        #[cfg(windows)]
        Err(e) => wic::decode_bytes(data).map_err(|_| e),
        #[cfg(target_os = "macos")]
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------- pixel helpers

pub fn has_alpha(img: &DynamicImage) -> bool {
    match img {
        DynamicImage::ImageLumaA8(b) => b.pixels().any(|p| p.0[1] < 255),
        DynamicImage::ImageRgba8(b) => b.pixels().any(|p| p.0[3] < 255),
        _ => img.color().has_alpha() && img.to_rgba8().pixels().any(|p| p.0[3] < 255),
    }
}

fn flatten(img: &DynamicImage) -> DynamicImage {
    let rgba = img.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (o, p) in out.pixels_mut().zip(rgba.pixels()) {
        let a = p.0[3] as u32;
        let mix = |c: u8| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
        *o = Rgb([mix(p.0[0]), mix(p.0[1]), mix(p.0[2])]);
    }
    DynamicImage::ImageRgb8(out)
}

fn drop_alpha(img: DynamicImage) -> DynamicImage {
    match img {
        DynamicImage::ImageLumaA8(_) => DynamicImage::ImageLuma8(img.to_luma8()),
        DynamicImage::ImageRgba8(_) => DynamicImage::ImageRgb8(img.to_rgb8()),
        other => other,
    }
}

/// Convert to a pixel layout the target encoder accepts.
fn prepare(img: DynamicImage, key: &str) -> DynamicImage {
    let img = normalise_depth(img);
    let alpha = has_alpha(&img);
    match key {
        "jpg" | "pdf" => {
            if alpha {
                flatten(&img)
            } else if matches!(img, DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_)) {
                img
            } else if matches!(img, DynamicImage::ImageLumaA8(_)) {
                DynamicImage::ImageLuma8(img.to_luma8())
            } else {
                DynamicImage::ImageRgb8(img.to_rgb8())
            }
        }
        "ico" => DynamicImage::ImageRgba8(img.to_rgba8()),
        "webp" | "avif" | "heic" | "gif" => {
            if alpha {
                DynamicImage::ImageRgba8(img.to_rgba8())
            } else {
                DynamicImage::ImageRgb8(img.to_rgb8())
            }
        }
        _ => {
            if alpha {
                img
            } else {
                drop_alpha(img)
            }
        }
    }
}

pub fn resize_exact(img: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    let w = w.max(1);
    let h = h.max(1);
    if (w, h) == img.dimensions() {
        return img.clone();
    }
    let src = normalise_depth(img.clone());
    let mut dst = DynamicImage::new(w, h, src.color());
    let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3)).use_alpha(true);
    match fr::Resizer::new().resize(&src, &mut dst, &opts) {
        Ok(()) => dst,
        Err(_) => src.resize_exact(w, h, image::imageops::FilterType::Lanczos3),
    }
}

/// Shrink to fit max_w × max_h (0 = no limit). Never enlarges.
pub fn resize_max(img: DynamicImage, max_w: i64, max_h: i64) -> DynamicImage {
    if max_w <= 0 && max_h <= 0 {
        return img;
    }
    let (w, h) = (img.width() as f64, img.height() as f64);
    let sw = if max_w > 0 { max_w as f64 / w } else { 1.0 };
    let sh = if max_h > 0 { max_h as f64 / h } else { 1.0 };
    let scale = sw.min(sh).min(1.0);
    if scale >= 1.0 {
        return img;
    }
    resize_exact(&img, (w * scale).round().max(1.0) as u32, (h * scale).round().max(1.0) as u32)
}

fn scale(img: &DynamicImage, factor: f64) -> DynamicImage {
    resize_exact(
        img,
        (img.width() as f64 * factor).round().max(1.0) as u32,
        (img.height() as f64 * factor).round().max(1.0) as u32,
    )
}

// ---------------------------------------------------------------- watermark

fn load_font(_names: &[&str]) -> Option<ab_glyph::FontVec> {
    #[cfg(windows)]
    let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Windows")).join("Fonts");
    #[cfg(windows)]
    return _names.iter().find_map(|n| std::fs::read(dir.join(n)).ok().and_then(|d| ab_glyph::FontVec::try_from_vec(d).ok()));
    #[cfg(target_os = "macos")]
    return ["Arial Bold.ttf", "Arial.ttf"].iter().find_map(|name| {
        let data = std::fs::read(Path::new("/System/Library/Fonts/Supplemental").join(name)).ok()?;
        ab_glyph::FontVec::try_from_vec(data).ok()
    });
}

/// Draw `text` into a new RGBA image (white text with a soft shadow) about `target_w` pixels wide.
fn text_mark(text: &str, target_w: u32) -> Option<RgbaImage> {
    use ab_glyph::{Font, PxScale, ScaleFont};
    let font = load_font(&["segoeuib.ttf", "arialbd.ttf", "segoeui.ttf", "arial.ttf"])?;
    let measure = |px: f32| -> (f32, f32, f32) {
        let f = font.as_scaled(PxScale::from(px));
        let mut w = 0.0;
        let mut prev = None;
        for c in text.chars() {
            let g = f.glyph_id(c);
            if let Some(p) = prev {
                w += f.kern(p, g);
            }
            w += f.h_advance(g);
            prev = Some(g);
        }
        (w, f.ascent(), f.descent())
    };
    let (w100, _, _) = measure(100.0);
    let size = (100.0 * target_w as f32 / w100.max(1.0)).max(8.0);
    let (tw, asc, desc) = measure(size);
    let pad = (size / 12.0).max(2.0);
    let width = (tw + pad * 3.0).ceil() as u32;
    let height = (asc - desc + pad * 3.0).ceil() as u32;
    let mut mark = RgbaImage::new(width.max(1), height.max(1));
    let scaled = font.as_scaled(PxScale::from(size));
    let draw = |mark: &mut RgbaImage, ox: f32, oy: f32, color: [u8; 4]| {
        let mut x = ox;
        let mut prev = None;
        for c in text.chars() {
            let gid = scaled.glyph_id(c);
            if let Some(p) = prev {
                x += scaled.kern(p, gid);
            }
            let glyph = gid.with_scale_and_position(PxScale::from(size), ab_glyph::point(x, oy + asc));
            x += scaled.h_advance(gid);
            prev = Some(gid);
            if let Some(outline) = font.outline_glyph(glyph) {
                let b = outline.px_bounds();
                outline.draw(|gx, gy, cov| {
                    let px = b.min.x as i32 + gx as i32;
                    let py = b.min.y as i32 + gy as i32;
                    if px < 0 || py < 0 || px >= mark.width() as i32 || py >= mark.height() as i32 {
                        return;
                    }
                    let a = (cov.clamp(0.0, 1.0) * color[3] as f32) as u8;
                    let dst = mark.get_pixel_mut(px as u32, py as u32);
                    *dst = blend(*dst, Rgba([color[0], color[1], color[2], a]));
                });
            }
        }
    };
    draw(&mut mark, pad * 2.0, pad * 2.0, [0, 0, 0, 150]); // soft shadow
    draw(&mut mark, pad, pad, [255, 255, 255, 255]);
    Some(mark)
}

fn blend(dst: Rgba<u8>, src: Rgba<u8>) -> Rgba<u8> {
    let sa = src.0[3] as f32 / 255.0;
    let da = dst.0[3] as f32 / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 {
        return Rgba([0, 0, 0, 0]);
    }
    let ch = |s: u8, d: u8| ((s as f32 * sa + d as f32 * da * (1.0 - sa)) / oa).round() as u8;
    Rgba([ch(src.0[0], dst.0[0]), ch(src.0[1], dst.0[1]), ch(src.0[2], dst.0[2]), (oa * 255.0).round() as u8])
}

fn watermark_mark(width: u32, opts: &ImageOptions) -> Option<RgbaImage> {
    let target_w = ((width as f64 * opts.wm_size.clamp(3, 100) as f64 / 100.0).round() as u32).max(16);
    let mut mark = if !opts.wm_image.is_empty() && Path::new(&opts.wm_image).is_file() {
        let logo = open(Path::new(&opts.wm_image), false).ok()?.img;
        let h = ((logo.height() as f64 * target_w as f64 / logo.width().max(1) as f64).round() as u32).max(1);
        resize_exact(&DynamicImage::ImageRgba8(logo.to_rgba8()), target_w, h).to_rgba8()
    } else if !opts.wm_text.trim().is_empty() {
        text_mark(opts.wm_text.trim(), target_w)?
    } else {
        return None;
    };
    let op = opts.wm_opacity.clamp(5, 100) as u32;
    for p in mark.pixels_mut() {
        p.0[3] = ((p.0[3] as u32 * op + 50) / 100) as u8;
    }
    Some(mark)
}

fn composite(base: &mut RgbaImage, mark: &RgbaImage, x: i64, y: i64) {
    for (mx, my, p) in mark.enumerate_pixels() {
        let bx = x + mx as i64;
        let by = y + my as i64;
        if bx < 0 || by < 0 || bx >= base.width() as i64 || by >= base.height() as i64 || p.0[3] == 0 {
            continue;
        }
        let d = base.get_pixel_mut(bx as u32, by as u32);
        *d = blend(*d, *p);
    }
}

pub fn apply_watermark(img: DynamicImage, opts: &ImageOptions) -> DynamicImage {
    if !opts.wm_enabled {
        return img;
    }
    let Some(mark) = watermark_mark(img.width(), opts) else { return img };
    let had_alpha = has_alpha(&img);
    let mut base = img.to_rgba8();
    let (bw, bh) = (base.width() as i64, base.height() as i64);
    let (mw, mh) = (mark.width() as i64, mark.height() as i64);
    let m = (bw.min(bh) as f64 * 0.03).round() as i64;
    if opts.wm_position == "tile" {
        let mut y = m;
        while y < bh {
            let row = (y - m) / (mh * 3).max(1);
            let mut x = m + (row % 2) * mw;
            while x < bw {
                if x + mw <= bw && y + mh <= bh {
                    composite(&mut base, &mark, x, y);
                }
                x += (mw * 2).max(1);
            }
            y += (mh * 3).max(1);
        }
    } else {
        let x = match opts.wm_position.as_str() {
            "tl" | "bl" => m,
            "center" => (bw - mw) / 2,
            _ => bw - mw - m,
        };
        let y = match opts.wm_position.as_str() {
            "tl" | "tr" => m,
            "center" => (bh - mh) / 2,
            _ => bh - mh - m,
        };
        composite(&mut base, &mark, x.max(0), y.max(0));
    }
    let out = DynamicImage::ImageRgba8(base);
    if had_alpha {
        out
    } else {
        DynamicImage::ImageRgb8(out.to_rgb8())
    }
}

fn watermark_active(opts: &ImageOptions) -> bool {
    opts.wm_enabled && (!opts.wm_text.trim().is_empty() || !opts.wm_image.is_empty())
}

// ---------------------------------------------------------------- encoding

#[derive(Default, Clone)]
pub struct Meta {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
}

/// An image on its way to an encoder. `quantized` = reduce to 256 colours when written as PNG.
#[derive(Clone)]
struct Work {
    img: DynamicImage,
    quantized: bool,
}

fn encode_jpeg(img: &DynamicImage, quality: i64, meta: &Meta) -> Result<Vec<u8>> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    let (w, h) = img.dimensions();
    if w > 65535 || h > 65535 {
        return Err("JPG can't be larger than 65535 pixels on a side.".into());
    }
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf, quality.clamp(1, 100) as u8);
    enc.set_progressive(true);
    enc.set_optimized_huffman_tables(true);
    enc.set_sampling_factor(if quality >= 90 { SamplingFactor::R_4_4_4 } else { SamplingFactor::R_4_2_0 });
    if let Some(icc) = &meta.icc {
        let _ = enc.add_icc_profile(icc);
    }
    if let Some(exif) = &meta.exif {
        if exif.len() < 65000 {
            let mut seg = b"Exif\0\0".to_vec();
            seg.extend_from_slice(exif);
            let _ = enc.add_app_segment(1, seg);
        }
    }
    let res = match img {
        DynamicImage::ImageLuma8(b) => enc.encode(b.as_raw(), w as u16, h as u16, ColorType::Luma),
        _ => {
            let rgb = img.to_rgb8();
            enc.encode(rgb.as_raw(), w as u16, h as u16, ColorType::Rgb)
        }
    };
    res.map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Reduce to a 256-colour palette (NeuQuant + Floyd–Steinberg) - typically 50-80% smaller PNGs.
fn quantize(img: &DynamicImage) -> (Vec<u8>, Vec<[u8; 4]>, u32, u32) {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let nq = color_quant::NeuQuant::new(10, 256, rgba.as_raw());
    let palette: Vec<[u8; 4]> = nq.color_map_rgba().chunks(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
    let mut err: Vec<[f32; 4]> = vec![[0.0; 4]; (w as usize + 2) * 2];
    let stride = w as usize + 2;
    let mut idx = vec![0u8; (w * h) as usize];
    for y in 0..h as usize {
        let (cur, next) = if y % 2 == 0 { (0, stride) } else { (stride, 0) };
        for v in &mut err[next..next + stride] {
            *v = [0.0; 4];
        }
        for x in 0..w as usize {
            let p = rgba.get_pixel(x as u32, y as u32).0;
            let e = err[cur + x + 1];
            let want: [f32; 4] = std::array::from_fn(|c| (p[c] as f32 + e[c]).clamp(0.0, 255.0));
            let q = [want[0] as u8, want[1] as u8, want[2] as u8, want[3] as u8];
            let i = nq.index_of(&q);
            idx[y * w as usize + x] = i as u8;
            let got = palette[i];
            let d: [f32; 4] = std::array::from_fn(|c| want[c] - got[c] as f32);
            for c in 0..4 {
                err[cur + x + 2][c] += d[c] * 7.0 / 16.0;
                err[next + x][c] += d[c] * 3.0 / 16.0;
                err[next + x + 1][c] += d[c] * 5.0 / 16.0;
                err[next + x + 2][c] += d[c] * 1.0 / 16.0;
            }
        }
    }
    (idx, palette, w, h)
}

fn png_info<'a>(w: u32, h: u32, meta: &'a Meta, color: png::ColorType, big: bool) -> png::Info<'a> {
    let mut info = png::Info::with_size(w, h);
    info.color_type = color;
    info.bit_depth = png::BitDepth::Eight;
    info.icc_profile = meta.icc.as_deref().map(std::borrow::Cow::Borrowed);
    info.exif_metadata = meta.exif.as_deref().map(std::borrow::Cow::Borrowed);
    let _ = big;
    info
}

fn encode_png(work: &Work, meta: &Meta) -> Result<Vec<u8>> {
    let img = &work.img;
    let (w, h) = img.dimensions();
    let big = w as u64 * h as u64 > 4_000_000; // big PNGs: much faster, ~1% bigger
    let mut buf = Vec::new();
    let e = |e: png::EncodingError| e.to_string();
    if work.quantized {
        let (idx, pal, w, h) = quantize(img);
        let mut info = png_info(w, h, meta, png::ColorType::Indexed, big);
        let plte: Vec<u8> = pal.iter().flat_map(|c| [c[0], c[1], c[2]]).collect();
        info.palette = Some(plte.into());
        if pal.iter().any(|c| c[3] < 255) {
            info.trns = Some(pal.iter().map(|c| c[3]).collect::<Vec<u8>>().into());
        }
        let mut enc = png::Encoder::with_info(&mut buf, info).map_err(e)?;
        enc.set_compression(if big { png::Compression::Balanced } else { png::Compression::High });
        let mut wr = enc.write_header().map_err(e)?;
        wr.write_image_data(&idx).map_err(e)?;
        wr.finish().map_err(e)?;
        return Ok(buf);
    }
    let (color, data): (png::ColorType, std::borrow::Cow<[u8]>) = match img {
        DynamicImage::ImageLuma8(b) => (png::ColorType::Grayscale, b.as_raw().into()),
        DynamicImage::ImageLumaA8(b) => (png::ColorType::GrayscaleAlpha, b.as_raw().into()),
        DynamicImage::ImageRgb8(b) => (png::ColorType::Rgb, b.as_raw().into()),
        DynamicImage::ImageRgba8(b) => (png::ColorType::Rgba, b.as_raw().into()),
        other => (png::ColorType::Rgba, other.to_rgba8().into_raw().into()),
    };
    let info = png_info(w, h, meta, color, big);
    let mut enc = png::Encoder::with_info(&mut buf, info).map_err(e)?;
        enc.set_compression(if big { png::Compression::Balanced } else { png::Compression::High });
        let mut wr = enc.write_header().map_err(e)?;
    wr.write_image_data(&data).map_err(e)?;
    wr.finish().map_err(e)?;
    Ok(buf)
}

fn webp_config(quality: i64) -> Result<webp::WebPConfig> {
    let mut cfg = webp::WebPConfig::new().map_err(|_| "WebP setup failed")?;
    cfg.quality = quality.clamp(0, 100) as f32;
    cfg.method = 4; // ~3x faster than 6, files only ~2% bigger
    Ok(cfg)
}

fn encode_webp(img: &DynamicImage, quality: i64, meta: &Meta) -> Result<Vec<u8>> {
    let cfg = webp_config(quality)?;
    let (w, h) = img.dimensions();
    let data = match img {
        DynamicImage::ImageRgba8(b) => webp::Encoder::from_rgba(b.as_raw(), w, h).encode_advanced(&cfg),
        _ => {
            let rgb = img.to_rgb8();
            webp::Encoder::from_rgb(rgb.as_raw(), w, h).encode_advanced(&cfg)
        }
    }
    .map_err(|e| format!("WebP encoding failed: {e:?}"))?;
    Ok(webp_add_metadata(data.to_vec(), w, h, meta))
}

/// Add ICC/EXIF chunks to a simple WebP file (RIFF, VP8/VP8L, or VP8X+ALPH+VP8).
fn webp_add_metadata(data: Vec<u8>, w: u32, h: u32, meta: &Meta) -> Vec<u8> {
    if (meta.icc.is_none() && meta.exif.is_none()) || data.len() < 20 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return data;
    }
    let mut chunks: Vec<([u8; 4], &[u8])> = vec![];
    let mut pos = 12;
    while pos + 8 <= data.len() {
        let id: [u8; 4] = data[pos..pos + 4].try_into().unwrap();
        let len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let end = (pos + 8 + len).min(data.len());
        chunks.push((id, &data[pos + 8..end]));
        pos = pos + 8 + len + (len & 1);
    }
    let mut flags = 0u8;
    let mut alpha = false;
    for (id, body) in &chunks {
        if id == b"ALPH" || (id == b"VP8L" && body.len() > 4 && (body[4] & 0x10) != 0) {
            alpha = true;
        }
    }
    if alpha {
        flags |= 0x10;
    }
    if meta.icc.is_some() {
        flags |= 0x20;
    }
    if meta.exif.is_some() {
        flags |= 0x08;
    }
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&(w - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(h - 1).to_le_bytes()[..3]);
    let mut out_chunks: Vec<([u8; 4], Vec<u8>)> = vec![(*b"VP8X", vp8x)];
    if let Some(icc) = &meta.icc {
        out_chunks.push((*b"ICCP", icc.clone()));
    }
    for (id, body) in &chunks {
        if id != b"VP8X" {
            out_chunks.push((*id, body.to_vec()));
        }
    }
    if let Some(exif) = &meta.exif {
        out_chunks.push((*b"EXIF", exif.clone()));
    }
    let mut body = b"WEBP".to_vec();
    for (id, b) in out_chunks {
        body.extend_from_slice(&id);
        body.extend_from_slice(&(b.len() as u32).to_le_bytes());
        body.extend_from_slice(&b);
        if b.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn encode_avif(img: &DynamicImage, quality: i64, meta: &Meta, speed: u8) -> Result<Vec<u8>> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let mut enc = ravif::Encoder::new().with_quality(quality.clamp(1, 100) as f32).with_speed(speed);
    if let Some(exif) = &meta.exif {
        enc = enc.with_exif(exif.clone());
    }
    let res = match img {
        DynamicImage::ImageRgba8(b) => {
            let px: Vec<ravif::RGBA8> = b.pixels().map(|p| ravif::RGBA8::new(p.0[0], p.0[1], p.0[2], p.0[3])).collect();
            enc.encode_rgba(ravif::Img::new(&px[..], w, h))
        }
        _ => {
            let rgb = img.to_rgb8();
            let px: Vec<ravif::RGB8> = rgb.pixels().map(|p| ravif::RGB8::new(p.0[0], p.0[1], p.0[2])).collect();
            enc.encode_rgb(ravif::Img::new(&px[..], w, h))
        }
    };
    res.map(|r| r.avif_file).map_err(|e| format!("AVIF encoding failed: {e}"))
}

fn encode_with_image_crate(img: &DynamicImage, fmt: image::ImageFormat) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, fmt).map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

fn encode_gif(img: &DynamicImage) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut enc = image::codecs::gif::GifEncoder::new_with_speed(&mut buf, 10);
        let rgba = img.to_rgba8();
        enc.encode_frame(image::Frame::new(rgba)).map_err(|e| e.to_string())?;
    }
    Ok(buf)
}

fn encode_tiff(img: &DynamicImage) -> Result<Vec<u8>> {
    use tiff::encoder::{colortype, Compression, TiffEncoder};
    let mut buf = Cursor::new(Vec::new());
    let (w, h) = img.dimensions();
    let e = |e: tiff::TiffError| e.to_string();
    let mut enc = TiffEncoder::new(&mut buf).map_err(e)?.with_compression(Compression::Lzw);
    match img {
        DynamicImage::ImageLuma8(b) => enc.write_image::<colortype::Gray8>(w, h, b.as_raw()).map_err(e)?,
        DynamicImage::ImageRgb8(b) => enc.write_image::<colortype::RGB8>(w, h, b.as_raw()).map_err(e)?,
        DynamicImage::ImageRgba8(b) => enc.write_image::<colortype::RGBA8>(w, h, b.as_raw()).map_err(e)?,
        other => {
            let b = other.to_rgba8();
            enc.write_image::<colortype::RGBA8>(w, h, b.as_raw()).map_err(e)?
        }
    }
    Ok(buf.into_inner())
}

fn encode_ico(img: &DynamicImage) -> Result<Vec<u8>> {
    use image::codecs::ico::{IcoEncoder, IcoFrame};
    let biggest = img.width().max(img.height());
    let mut sizes: Vec<u32> = [16, 24, 32, 48, 64, 128, 256].into_iter().filter(|s| *s <= biggest).collect();
    if sizes.is_empty() {
        sizes.push(16);
    }
    let mut pngs = vec![];
    for s in &sizes {
        // fit into a square, centred on a transparent canvas
        let f = *s as f64 / img.width().max(img.height()) as f64;
        let small = resize_exact(img, (img.width() as f64 * f).round() as u32, (img.height() as f64 * f).round() as u32).to_rgba8();
        let mut canvas = RgbaImage::new(*s, *s);
        image::imageops::overlay(&mut canvas, &small, ((s - small.width()) / 2) as i64, ((s - small.height()) / 2) as i64);
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(canvas.as_raw(), *s, *s, image::ExtendedColorType::Rgba8)
            .map_err(|e| e.to_string())?;
        pngs.push((png, *s));
    }
    let frames: Vec<IcoFrame> = pngs
        .iter()
        .map(|(d, s)| IcoFrame::with_encoded(d.as_slice(), *s, *s, image::ExtendedColorType::Rgba8))
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    IcoEncoder::new(&mut buf).encode_images(&frames).map_err(|e| e.to_string())?;
    Ok(buf)
}

use image::ImageEncoder;

fn encode(work: &Work, key: &str, quality: i64, meta: &Meta, opts: &ImageOptions) -> Result<Vec<u8>> {
    let img = &work.img;
    match key {
        "jpg" => encode_jpeg(img, quality, meta),
        "png" => {
            let w = Work { img: img.clone(), quantized: work.quantized || opts.png_reduce_colors };
            encode_png(&w, meta)
        }
        "webp" => encode_webp(img, quality, meta),
        "avif" => encode_avif(img, quality, meta, 6),
        #[cfg(windows)]
        "heic" => wic::encode_heic(&img.to_rgba8(), quality),
        #[cfg(target_os = "macos")]
        "heic" => Err("Choose another output format to convert a HEIC image on macOS.".into()),
        "gif" => encode_gif(img),
        "bmp" => encode_with_image_crate(img, image::ImageFormat::Bmp),
        "tiff" => encode_tiff(img),
        "ico" => encode_ico(img),
        "pdf" => {
            let jpg = encode_jpeg(img, quality, &Meta { icc: None, exif: None })?;
            Ok(pdf::images_to_pdf(&[pdf::PdfImage::from_jpeg(jpg, img)]))
        }
        _ => Err(format!("Unknown format: {key}")),
    }
}

/// Quarter-area preview stitched from n×n full-resolution tiles spread over the image.
/// Unlike a downscaled copy it keeps the original detail level, so its encoded size
/// tracks the full image's size closely at every quality setting.
fn mosaic(img: &DynamicImage, n: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    let (tw, th) = ((w / (2 * n)).max(1), (h / (2 * n)).max(1));
    let mut out = DynamicImage::new(tw * n, th * n, img.color());
    for i in 0..n {
        for j in 0..n {
            let x = (((i as f64 + 0.5) * w as f64 / n as f64) - tw as f64 / 2.0).max(0.0) as u32;
            let y = (((j as f64 + 0.5) * h as f64 / n as f64) - th as f64 / 2.0).max(0.0) as u32;
            let tile = img.crop_imm(x.min(w - tw), y.min(h - th), tw, th);
            image::imageops::replace(&mut out, &tile, (i * tw) as i64, (j * th) as i64);
        }
    }
    out
}

/// Highest quality <= top whose encode fits in target bytes, or None.
/// Big images: binary-search on a quarter-area preview (4x cheaper), scaled by the
/// measured full/preview size ratio, then confirm at full size.
fn search_quality(work: &Work, key: &str, top: i64, meta: &Meta, opts: &ImageOptions, target: usize, top_size: usize) -> Result<Option<(Vec<u8>, i64)>> {
    let small = (work.img.width() as u64 * work.img.height() as u64) < 2_000_000;
    let proxy = if small { work.clone() } else { Work { img: mosaic(&work.img, 4), quantized: work.quantized } };
    let mut cache = std::collections::HashMap::<i64, usize>::new();
    let mut psize = |q: i64| -> Result<usize> {
        if let Some(v) = cache.get(&q) {
            return Ok(*v);
        }
        let n = encode(&proxy, key, q, meta, opts)?.len();
        cache.insert(q, n);
        Ok(n)
    };
    let mut ratio = if small { 1.0 } else { top_size as f64 / psize(top)?.max(1) as f64 };
    let mut hi = top - 1;
    for _ in 0..4 {
        let (mut lo, mut guess) = (MIN_QUALITY, None);
        while lo <= hi {
            let mid = (lo + hi) / 2;
            if psize(mid)? as f64 * ratio <= target as f64 {
                guess = Some(mid);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        let Some(g) = guess else { return Ok(None) };
        let d = encode(work, key, g, meta, opts)?;
        if small || d.len() <= target {
            return Ok(Some((d, g)));
        }
        ratio = d.len() as f64 / psize(g)?.max(1) as f64; // estimate was optimistic: recalibrate and retry below
        hi = g - 1;
    }
    Ok(None)
}

/// Find the best quality / size combination that lands under `target` bytes.
fn fit_to_size(img: DynamicImage, key: &str, opts: &ImageOptions, meta: &Meta, target: usize) -> Result<(Vec<u8>, String)> {
    let mut best: Option<Vec<u8>> = None;
    let mut note = String::new();
    let mut work = Work { img, quantized: false };
    let join = |note: &str, extra: String| if note.is_empty() { extra } else { format!("{note}, {extra}") };
    for _ in 0..8 {
        let smallest;
        if LOSSY.contains(&key) {
            let top = opts.quality.max(MIN_QUALITY);
            let data = encode(&work, key, top, meta, opts)?;
            if data.len() <= target {
                return Ok((data, if note.is_empty() { format!("quality {top}") } else { note }));
            }
            if let Some((found, q)) = search_quality(&work, key, top, meta, opts, target, data.len())? {
                return Ok((found, join(&note, format!("quality {q}"))));
            }
            smallest = encode(&work, key, MIN_QUALITY, meta, opts)?;
        } else {
            smallest = encode(&work, key, 0, meta, opts)?;
            if smallest.len() <= target {
                return Ok((smallest, if note.is_empty() { "fits".into() } else { note }));
            }
            if key == "png" && !opts.png_reduce_colors && !work.quantized {
                work.quantized = true;
                note = "reduced to 256 colours".into();
                continue;
            }
        }
        let len = smallest.len();
        if best.as_ref().is_none_or(|b| len < b.len()) {
            best = Some(smallest);
        }
        let factor = (target as f64 / len as f64).sqrt() * 0.92;
        if work.img.width() as f64 * factor < 16.0 || work.img.height() as f64 * factor < 16.0 {
            break;
        }
        work.img = scale(&work.img, factor);
        note = format!("resized to {}×{}", work.img.width(), work.img.height());
    }
    let best = match best {
        Some(b) => b,
        None => encode(&work, key, MIN_QUALITY, meta, opts)?,
    };
    Ok((best, format!("couldn't reach {}; smallest possible", human_size(target as f64))))
}

// ---------------------------------------------------------------- animation

fn encode_animation(frames: Vec<Frame>, key: &str, opts: &ImageOptions, edit: Option<&ImageEdit>) -> Result<Vec<u8>> {
    let mut imgs = vec![];
    let mut delays = vec![];
    for f in frames {
        let d = apply_edit(DynamicImage::ImageRgba8(f.img), edit);
        let d = apply_watermark(resize_max(d, opts.max_width, opts.max_height), opts);
        imgs.push(d.to_rgba8());
        delays.push(f.delay_ms);
    }
    let (w, h) = imgs[0].dimensions();
    match key {
        "gif" => {
            let mut buf = Vec::new();
            {
                let mut enc = image::codecs::gif::GifEncoder::new_with_speed(&mut buf, 10);
                enc.set_repeat(image::codecs::gif::Repeat::Infinite).map_err(|e| e.to_string())?;
                for (img, d) in imgs.into_iter().zip(delays) {
                    let fr = image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(d, 1));
                    enc.encode_frame(fr).map_err(|e| e.to_string())?;
                }
            }
            Ok(buf)
        }
        "webp" => {
            let cfg = webp_config(opts.quality)?;
            let mut enc = webp::AnimEncoder::new(w, h, &cfg);
            enc.set_loop_count(0);
            let mut t = 0i32;
            for (img, d) in imgs.iter().zip(&delays) {
                enc.add_frame(webp::AnimFrame::from_rgba(img.as_raw(), w, h, t));
                t += *d as i32;
            }
            let data = enc.try_encode().map_err(|e| format!("WebP animation failed: {e:?}"))?;
            Ok(data.to_vec())
        }
        "png" => {
            let mut buf = Vec::new();
            let e = |e: png::EncodingError| e.to_string();
            {
                let mut enc = png::Encoder::new(&mut buf, w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_compression(png::Compression::Balanced);
                enc.set_animated(imgs.len() as u32, 0).map_err(e)?;
                let mut wr = enc.write_header().map_err(e)?;
                for (img, d) in imgs.iter().zip(&delays) {
                    wr.set_frame_delay((*d).min(65535) as u16, 1000).map_err(e)?;
                    wr.write_image_data(img.as_raw()).map_err(e)?;
                }
                wr.finish().map_err(e)?;
            }
            Ok(buf)
        }
        _ => Err("This format can't animate.".into()),
    }
}

// ---------------------------------------------------------------- archive compression

/// Why an archive picture wasn't converted.
#[derive(Debug)]
pub enum ArchiveImageError {
    /// left as it is on purpose (the reason is shown in the report)
    Keep(String),
    Failed(String),
}

/// Does this ICC profile describe plain sRGB (so dropping it changes nothing)?
fn icc_is_srgb(icc: &[u8]) -> bool {
    let ascii: String = icc.iter().map(|b| if b.is_ascii_graphic() || *b == b' ' { *b as char } else { ' ' }).collect();
    let utf16: String = icc.as_chunks::<2>().0.iter().map(|c| if c[0] == 0 && c[1].is_ascii_graphic() { c[1] as char } else { ' ' }).collect();
    let has = |s: &str| ascii.contains(s) || utf16.contains(s);
    has("sRGB") || has("IEC61966-2")
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// JPEG extras that a plain re-encode would throw away: motion photos, HDR gain maps, depth maps,
/// ratings, keywords and face tags. Such photos are left alone.
fn jpeg_extras(data: &[u8]) -> Option<&'static str> {
    jpeg_extras_for(data, false)
}

/// `keep_tags`: the target keeps ratings/keywords/face tags (lossless JPEG XL holds the file byte for byte).
fn jpeg_extras_for(data: &[u8], keep_tags: bool) -> Option<&'static str> {
    let head = &data[..data.len().min(256 * 1024)];
    if contains(head, b"MotionPhoto") || contains(head, b"MicroVideo") {
        return Some("motion photo (the video part would be lost)");
    }
    if contains(head, b"hdrgm:") || contains(head, b"GainMap") {
        return Some("HDR photo (the HDR part would be lost)");
    }
    if contains(head, b"MPF\0") {
        return Some("holds extra pictures (depth map or HDR layer)");
    }
    for tag in [&b"dc:subject"[..], b"xmp:Rating", b"MicrosoftPhoto:Rating", b"hierarchicalSubject", b"mwg-rs:Regions"] {
        if !keep_tags && contains(head, tag) {
            return Some("has ratings, keywords or face tags that the new format can't keep");
        }
    }
    // anything stored after the end of the picture (e.g. Samsung motion photos)
    let tail = &data[data.len().saturating_sub(64 * 1024)..];
    let end = tail.windows(2).rposition(|w| w == [0xFF, 0xD9]);
    match end {
        Some(i) if tail.len() - (i + 2) <= 32 => None,
        _ => Some("has extra data after the picture (e.g. a motion photo)"),
    }
}

fn is_multipage_tiff(data: &[u8]) -> bool {
    let Ok(mut d) = tiff::decoder::Decoder::new(Cursor::new(data)) else { return false };
    d.more_images() && d.next_image().is_ok()
}

/// Before a JPEG photo becomes JPEG XL: is there anything in it that would be lost in practice?
/// (Motion photos, HDR gain maps and extra pictures only work in apps when they stay JPEGs.)
pub fn jxl_photo_check(src: &Path, lossless: bool) -> std::result::Result<(), ArchiveImageError> {
    let data = std::fs::read(src).map_err(|e| ArchiveImageError::Failed(format!("can't read it: {e}")))?;
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return Err(ArchiveImageError::Keep("not really a JPEG inside".into()));
    }
    match jpeg_extras_for(&data, lossless) {
        Some(why) => Err(ArchiveImageError::Keep(why.into())),
        None => Ok(()),
    }
}

/// Archive compression for one picture: JPEG photos -> AVIF at `avif_quality`; PNG/BMP/TIFF/TGA ->
/// lossless WebP (checked pixel for pixel). Keeps EXIF (dates, camera, location) and colour profiles.
/// Returns (encoded file, extension).
pub fn archive_encode(src: &Path, avif_quality: i64) -> std::result::Result<(Vec<u8>, &'static str), ArchiveImageError> {
    use ArchiveImageError::{Failed, Keep};
    let data = std::fs::read(src).map_err(|e| Failed(format!("can't read it: {e}")))?;
    let ext = ext_lower(src);
    let photo = matches!(ext.as_str(), "jpg" | "jpeg" | "jfif" | "jpe");
    if photo {
        if let Some(why) = jpeg_extras(&data) {
            return Err(Keep(why.into()));
        }
    } else if matches!(ext.as_str(), "tif" | "tiff") && is_multipage_tiff(&data) {
        return Err(Keep("multi-page TIFF".into()));
    }
    let reader = ImageReader::new(Cursor::new(&data)).with_guessed_format().map_err(|e| Failed(e.to_string()))?;
    let format = reader.format().ok_or_else(|| Failed("unknown picture format".into()))?;
    if format == image::ImageFormat::Png {
        if let Ok(d) = image::codecs::png::PngDecoder::new(Cursor::new(&data)) {
            if d.is_apng().unwrap_or(false) {
                return Err(Keep("animated PNG".into()));
            }
        }
    }
    let mut dec = reader.into_decoder().map_err(|e| Failed(e.to_string()))?;
    let (w, h) = dec.dimensions();
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(Keep("too large".into()));
    }
    use image::ColorType::*;
    let color = dec.color_type();
    if !matches!(color, L8 | La8 | Rgb8 | Rgba8) {
        return Err(Keep("16-bit or HDR picture (would lose detail)".into()));
    }
    let icc = dec.icc_profile().ok().flatten();
    let exif = dec.exif_metadata().ok().flatten().map(strip_exif_prefix);
    let orientation = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(|e| Failed(e.to_string()))?;
    img.apply_orientation(orientation);
    let exif = exif.map(|mut e| {
        exif_reset_orientation(&mut e);
        e
    });
    if photo {
        if icc.as_deref().is_some_and(|p| !icc_is_srgb(p)) {
            return Err(Keep("wide-colour profile (AVIF would shift the colours)".into()));
        }
        let meta = Meta { icc: None, exif };
        let img = if has_alpha(&img) { img } else { DynamicImage::ImageRgb8(img.to_rgb8()) };
        let out = encode_avif(&img, avif_quality, &meta, 6).map_err(Failed)?;
        return Ok((out, "avif"));
    }
    if w > 16383 || h > 16383 {
        return Err(Keep("too large for WebP (over 16383 pixels)".into()));
    }
    let rgba = has_alpha(&img);
    let img = if rgba { DynamicImage::ImageRgba8(img.to_rgba8()) } else { DynamicImage::ImageRgb8(img.to_rgb8()) };
    let mut cfg = webp::WebPConfig::new().map_err(|_| Failed("WebP setup failed".into()))?;
    cfg.lossless = 1;
    cfg.exact = 1; // keep the colour of fully transparent pixels too: truly lossless
    cfg.quality = 75.0; // effort
    cfg.method = 4;
    let encoded = match &img {
        DynamicImage::ImageRgba8(b) => webp::Encoder::from_rgba(b.as_raw(), w, h).encode_advanced(&cfg),
        other => webp::Encoder::from_rgb(other.as_bytes(), w, h).encode_advanced(&cfg),
    }
    .map_err(|e| Failed(format!("WebP encoding failed: {e:?}")))?
    .to_vec();
    // prove it's lossless before anything is replaced
    let back = image::load_from_memory_with_format(&encoded, image::ImageFormat::WebP).map_err(|e| Failed(format!("the WebP couldn't be read back: {e}")))?;
    let same = if rgba { back.to_rgba8().as_raw() == img.as_bytes() } else { back.to_rgb8().as_raw() == img.as_bytes() };
    if !same {
        return Err(Failed("the WebP didn't match the original pixel for pixel".into()));
    }
    Ok((webp_add_metadata(encoded, w, h, &Meta { icc, exif }), "webp"))
}

// ---------------------------------------------------------------- public API

/// Return (format key, file extension) for the output.
fn resolve(src: &Path, fmt: &str) -> (String, String) {
    if fmt == "same" {
        let ext = ext_lower(src);
        return match same_format(&ext) {
            Some(k) => (k.to_string(), ext),
            None => ("png".into(), "png".into()),
        };
    }
    (fmt.to_string(), fmt.to_string())
}

pub struct Rendered {
    pub data: Vec<u8>,
    pub ext: String,
    pub note: String,
    pub compressing: bool,
}

/// Encode one image in memory. Shared by real conversions and the live preview / size estimate.
pub fn render(src: &Path, opts: &ImageOptions, edit: Option<&ImageEdit>) -> Result<Rendered> {
    let (key, ext) = resolve(src, &opts.fmt);
    let loaded = open(src, ANIMATABLE.contains(&key.as_str()) || ["gif", "webp", "png", "apng"].contains(&ext_lower(src).as_str()))?;
    let mut note = String::new();
    let data = match loaded.frames {
        Some(frames) if ANIMATABLE.contains(&key.as_str()) => {
            note = format!("{} frames", frames.len());
            encode_animation(frames, &key, opts, edit)?
        }
        frames => {
            let meta = Meta { icc: loaded.icc, exif: if opts.strip_metadata { None } else { loaded.exif } };
            let mut img = apply_edit(loaded.img, edit);
            img = resize_max(img, opts.max_width, opts.max_height);
            img = apply_watermark(img, opts);
            let img = prepare(img, &key);
            let data = if opts.target_kb > 0 {
                let (d, n) = fit_to_size(img, &key, opts, &meta, (opts.target_kb * 1024) as usize)?;
                note = n;
                d
            } else {
                encode(&Work { img, quantized: false }, &key, opts.quality, &meta, opts)?
            };
            if frames.is_some() {
                note = "first frame only (format can't animate)".into();
            }
            data
        }
    };
    Ok(Rendered { data, ext, note, compressing: opts.fmt == "same" })
}

/// Convert/compress one image. Returns (output path, short note); the output equals `src` when skipped.
pub fn convert_image(src: &Path, out_dir: Option<&Path>, opts: &ImageOptions, edit: Option<&ImageEdit>, name: Option<&str>) -> Result<(PathBuf, String)> {
    let r = render(src, opts, edit)?;
    let changed = edit.is_some_and(ImageEdit::active) || watermark_active(opts);
    let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(u64::MAX);
    if r.compressing && !changed && r.data.len() as u64 >= size {
        return Ok((src.to_path_buf(), "already optimal - kept original".into()));
    }
    let suffix = if changed && r.compressing { "_edited" } else if r.compressing { "_compressed" } else { "" };
    let out = output_path(src, &r.ext, out_dir, suffix, name);
    if let Some(p) = out.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    std::fs::write(&out, &r.data).map_err(|e| e.to_string())?;
    Ok((out, r.note))
}

/// Put several images into one multi-page PDF (in list order).
pub fn combine_to_pdf(items: &[(PathBuf, Option<ImageEdit>)], out_dir: Option<&Path>, opts: &ImageOptions, name: Option<&str>) -> Result<(PathBuf, String)> {
    let mut pages = vec![];
    for (src, edit) in items {
        let img = open(src, false)?.img;
        let img = apply_watermark(resize_max(apply_edit(img, edit.as_ref()), opts.max_width, opts.max_height), opts);
        let img = prepare(img, "pdf");
        let jpg = encode_jpeg(&img, opts.quality, &Meta::default())?;
        pages.push(pdf::PdfImage::from_jpeg(jpg, &img));
    }
    if pages.is_empty() {
        return Err("No images to combine.".into());
    }
    let first = &items[0].0;
    let folder = out_dir.map(Path::to_path_buf).unwrap_or_else(|| first.parent().unwrap_or(Path::new(".")).to_path_buf());
    let out = output_path(&folder.join("Combined.pdf"), "pdf", Some(&folder), "", name);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    std::fs::write(&out, pdf::images_to_pdf(&pages)).map_err(|e| e.to_string())?;
    Ok((out, format!("{} pages", pages.len())))
}

pub fn rgba_from(img: &DynamicImage) -> RgbaImage {
    img.to_rgba8()
}

#[allow(dead_code)]
pub fn gray(img: &DynamicImage) -> GrayImage {
    img.to_luma8()
}

#[allow(dead_code)]
pub fn gray_alpha(img: &DynamicImage) -> GrayAlphaImage {
    img.to_luma_alpha8()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DynamicImage {
        let mut img = RgbImage::new(640, 480);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8]);
        }
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn encodes_every_format() {
        let img = sample();
        let opts = ImageOptions::default();
        for key in ["jpg", "png", "webp", "gif", "bmp", "tiff", "ico", "pdf"] {
            let w = Work { img: prepare(img.clone(), key), quantized: false };
            let d = encode(&w, key, 80, &Meta::default(), &opts).unwrap();
            assert!(d.len() > 100, "{key}");
        }
    }

    #[test]
    fn fits_target() {
        let opts = ImageOptions { fmt: "jpg".into(), target_kb: 20, ..Default::default() };
        let (d, _) = fit_to_size(sample(), "jpg", &opts, &Meta::default(), 20 * 1024).unwrap();
        assert!(d.len() <= 20 * 1024);
    }

    #[test]
    fn png_quantize_roundtrip() {
        let w = Work { img: sample(), quantized: true };
        let d = encode_png(&w, &Meta::default()).unwrap();
        let back = image::load_from_memory(&d).unwrap();
        assert_eq!(back.dimensions(), (640, 480));
    }

    #[test]
    fn edit_crop_rotate() {
        let e = ImageEdit { rotate: 90, crop: Some([0.0, 0.0, 0.5, 0.5]), ..Default::default() };
        let out = apply_edit(sample(), Some(&e));
        assert_eq!(out.dimensions(), (240, 320));
    }

    #[test]
    fn exif_orientation_reset() {
        // little-endian TIFF with one IFD entry: orientation = 6
        let mut e = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
        exif_reset_orientation(&mut e);
        assert_eq!(e[18], 1);
    }
}
