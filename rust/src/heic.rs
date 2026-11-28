//! iPhone photos (HEIC) -> JPEG XL for archive compression, so they open on PCs without Microsoft's paid
//! HEVC extension. Windows decodes the HEIC; the EXIF (date, camera, location) and colour profile (Display P3)
//! are read from the file and carried into the JPEG XL.
//!
//! Photos with parts that would be lost are left alone: HDR gain maps, depth maps and portrait mattes,
//! 10-bit pictures, and image sequences (bursts/animations).

use std::borrow::Cow;
use std::path::Path;

use crate::{images, jxl, wic};

#[derive(Debug, Default, PartialEq)]
pub struct HeicInfo {
    /// EXIF as a TIFF block ("II*\0..." / "MM\0*...")
    pub exif: Option<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
    /// why it should be left alone
    pub skip: Option<&'static str>,
}

fn u16_at(d: &[u8], i: usize) -> Option<u64> {
    d.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as u64)
}

fn u32_at(d: &[u8], i: usize) -> Option<u64> {
    d.get(i..i + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64)
}

fn uint(d: &[u8], i: usize, size: usize) -> Option<u64> {
    match size {
        0 => Some(0),
        2 => u16_at(d, i),
        4 => u32_at(d, i),
        8 => d.get(i..i + 8).map(|b| u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))),
        _ => None,
    }
}

/// The boxes in `d`: (type, body).
fn boxes(d: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = vec![];
    let mut i = 0usize;
    while i + 8 <= d.len() {
        let Some(mut size) = u32_at(d, i) else { break };
        let kind: [u8; 4] = d[i + 4..i + 8].try_into().unwrap_or([0; 4]);
        let mut head = 8;
        if size == 1 {
            let Some(s) = uint(d, i + 8, 8) else { break };
            size = s;
            head = 16;
        } else if size == 0 {
            size = (d.len() - i) as u64;
        }
        let end = i.saturating_add(size as usize);
        if size < head as u64 || end > d.len() {
            break;
        }
        out.push((kind, &d[i + head..end]));
        i = end;
    }
    out
}

fn child<'a>(d: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(d).into_iter().find(|(k, _)| k == kind).map(|(_, b)| b)
}

/// Read what matters for conversion from a HEIC file's bytes.
pub fn inspect(d: &[u8]) -> HeicInfo {
    let mut info = HeicInfo::default();
    let top = boxes(d);
    if let Some((_, ftyp)) = top.iter().find(|(k, _)| k == b"ftyp") {
        if ftyp.chunks(4).any(|b| b == b"msf1" || b == b"hevs") {
            info.skip = Some("image sequence (burst or animation)");
            return info;
        }
    }
    let Some((_, meta)) = top.iter().find(|(k, _)| k == b"meta") else {
        info.skip = Some("not a HEIC photo inside");
        return info;
    };
    let meta = meta.get(4..).unwrap_or(&[]); // FullBox header
    // properties: colour profile, bit depth, auxiliary pictures
    if let Some(ipco) = child(meta, b"iprp").and_then(|p| child(p, b"ipco")) {
        for (k, b) in boxes(ipco) {
            match &k {
                b"colr" if info.icc.is_none() && (b.starts_with(b"prof") || b.starts_with(b"rICC")) => info.icc = Some(b[4..].to_vec()),
                b"pixi" => {
                    let n = b.get(4).copied().unwrap_or(0) as usize;
                    if b.get(5..5 + n).is_some_and(|bits| bits.iter().any(|&x| x > 8)) {
                        info.skip = Some("10-bit or HDR picture (would lose detail)");
                    }
                }
                b"auxC" => {
                    let urn = String::from_utf8_lossy(b.get(4..).unwrap_or(&[]));
                    if !urn.contains("auxid:1") && !urn.contains("alpha") {
                        info.skip = Some(if urn.contains("hdrgainmap") { "HDR photo (the HDR part would be lost)" } else { "holds extra pictures (depth map or portrait matte)" });
                    }
                }
                _ => {}
            }
        }
    }
    // the EXIF item: find its id in iinf, its location in iloc
    let exif_id = child(meta, b"iinf").and_then(|iinf| {
        let v = *iinf.first()?;
        let start = if v == 0 { 6 } else { 8 };
        boxes(iinf.get(start..)?).into_iter().filter(|(k, _)| k == b"infe").find_map(|(_, e)| {
            let ver = *e.first()?;
            let (id, ty) = match ver {
                2 => (u16_at(e, 4)?, e.get(8..12)?),
                3 => (u32_at(e, 4)?, e.get(10..14)?),
                _ => return None,
            };
            (ty == b"Exif").then_some(id)
        })
    });
    if let (Some(id), Some(iloc)) = (exif_id, child(meta, b"iloc")) {
        info.exif = exif_from_iloc(iloc, id, d);
    }
    info
}

fn exif_from_iloc(iloc: &[u8], want: u64, file: &[u8]) -> Option<Vec<u8>> {
    let v = *iloc.first()?;
    let sizes = *iloc.get(4)?;
    let (off_size, len_size) = ((sizes >> 4) as usize, (sizes & 15) as usize);
    let more = *iloc.get(5)?;
    let (base_size, index_size) = ((more >> 4) as usize, if v >= 1 { (more & 15) as usize } else { 0 });
    let (count, mut i) = if v < 2 { (u16_at(iloc, 6)?, 8) } else { (u32_at(iloc, 6)?, 10) };
    for _ in 0..count {
        let id = if v < 2 {
            i += 2;
            u16_at(iloc, i - 2)?
        } else {
            i += 4;
            u32_at(iloc, i - 4)?
        };
        let method = if v >= 1 {
            i += 2;
            u16_at(iloc, i - 2)? & 15
        } else {
            0
        };
        i += 2; // data reference index
        let base = uint(iloc, i, base_size)?;
        i += base_size;
        let extents = u16_at(iloc, i)?;
        i += 2;
        let mut data = vec![];
        for _ in 0..extents {
            i += index_size;
            let off = uint(iloc, i, off_size)?;
            i += off_size;
            let len = uint(iloc, i, len_size)?;
            i += len_size;
            if id == want && method == 0 {
                let s = (base + off) as usize;
                let e = if len == 0 { file.len() } else { s.checked_add(len as usize)? };
                data.extend_from_slice(file.get(s..e)?);
            }
        }
        if id == want {
            // the item starts with the offset of the TIFF header ("Exif\0\0" usually sits in between)
            let skip = u32_at(&data, 0)? as usize;
            let tiff = data.get(4 + skip..)?;
            return (tiff.starts_with(b"II") || tiff.starts_with(b"MM")).then(|| tiff.to_vec());
        }
    }
    None
}

/// Convert one HEIC photo to JPEG XL at `quality`, keeping EXIF and the colour profile.
pub fn to_jxl(src: &Path, out: &Path, quality: i64) -> Result<(), images::ArchiveImageError> {
    use images::ArchiveImageError::{Failed, Keep};
    let data = std::fs::read(src).map_err(|e| Failed(format!("can't read it: {e}")))?;
    let info = inspect(&data);
    if let Some(why) = info.skip {
        return Err(Keep(why.into()));
    }
    // Windows turns it upright; the colours stay as they are (the profile goes along with them)
    let img = wic::decode_unmanaged(src).map_err(|e| {
        if e.to_lowercase().contains("codec") || e.contains("0x88982F50") {
            Keep("needs Microsoft's HEIF/HEVC extensions to read".into())
        } else {
            Failed(format!("Windows couldn't read it: {e}"))
        }
    })?;
    let exif = info.exif.map(|mut e| {
        images::exif_reset_orientation(&mut e);
        e
    });
    let opaque = img.pixels().all(|p| p.0[3] == 255);
    let (w, h) = img.dimensions();
    let png = std::env::temp_dir().join(format!("fc-heic-{}.png", fastrand::u64(..)));
    let write = || -> Result<(), String> {
        let f = std::io::BufWriter::new(std::fs::File::create(&png).map_err(|e| e.to_string())?);
        let mut pinfo = png::Info::with_size(w, h);
        pinfo.color_type = if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba };
        pinfo.bit_depth = png::BitDepth::Eight;
        pinfo.icc_profile = info.icc.as_deref().map(Cow::Borrowed);
        pinfo.exif_metadata = exif.as_deref().map(Cow::Borrowed);
        let mut enc = png::Encoder::with_info(f, pinfo).map_err(|e| e.to_string())?;
        enc.set_compression(png::Compression::Fast);
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        if opaque {
            let rgb: Vec<u8> = img.pixels().flat_map(|p| [p.0[0], p.0[1], p.0[2]]).collect();
            wr.write_image_data(&rgb).map_err(|e| e.to_string())
        } else {
            wr.write_image_data(img.as_raw()).map_err(|e| e.to_string())
        }
    };
    let r = write().and_then(|_| jxl::encode_lossy(&png, out, quality));
    let _ = std::fs::remove_file(&png);
    r.map_err(Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// A minimal HEIC layout: ftyp, meta (iinf with an Exif item, iloc pointing into mdat, a P3 profile).
    fn sample(aux: Option<&str>) -> Vec<u8> {
        let tiff = b"MM\0*\0\0\0\x08\0\0".to_vec();
        let mut exif_item = 6u32.to_be_bytes().to_vec();
        exif_item.extend_from_slice(b"Exif\0\0");
        exif_item.extend_from_slice(&tiff);
        let ftyp = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
        let infe = |id: u16, ty: &[u8; 4]| bx(b"infe", &[&[2, 0, 0, 0][..], &id.to_be_bytes(), &[0, 0], ty, b"\0"].concat());
        let iinf = bx(b"iinf", &[&[0, 0, 0, 0, 0, 2][..], &infe(1, b"hvc1"), &infe(2, b"Exif")].concat());
        let mut ipco_body = bx(b"colr", &[&b"prof"[..], b"ICCDATA"].concat());
        if let Some(urn) = aux {
            ipco_body.extend(bx(b"auxC", &[&[0, 0, 0, 0][..], urn.as_bytes(), b"\0"].concat()));
        }
        let iprp = bx(b"iprp", &bx(b"ipco", &ipco_body));
        // iloc v0: offset 4 bytes, length 4 bytes, no base offset; the offset is patched in below
        let iloc_for = |off: u32| {
            let mut b = vec![0, 0, 0, 0, 0x44, 0x00, 0, 1, 0, 2, 0, 0, 0, 1];
            b.extend_from_slice(&off.to_be_bytes());
            b.extend_from_slice(&(exif_item.len() as u32).to_be_bytes());
            bx(b"iloc", &b)
        };
        let build = |off: u32| {
            let meta = bx(b"meta", &[&[0, 0, 0, 0][..], &iinf, &iprp, &iloc_for(off)].concat());
            [ftyp.clone(), meta].concat()
        };
        let head_len = build(0).len() as u32;
        let mut file = build(head_len + 8);
        file.extend(bx(b"mdat", &exif_item));
        file
    }

    #[test]
    fn reads_exif_and_profile() {
        let info = inspect(&sample(None));
        assert_eq!(info.icc.as_deref(), Some(&b"ICCDATA"[..]));
        assert_eq!(info.exif.as_deref(), Some(&b"MM\0*\0\0\0\x08\0\0"[..]));
        assert_eq!(info.skip, None);
    }

    #[test]
    fn skips_what_would_be_lost() {
        assert!(inspect(&sample(Some("urn:com:apple:photo:2020:aux:hdrgainmap"))).skip.unwrap().contains("HDR"));
        assert!(inspect(&sample(Some("urn:mpeg:hevc:2015:auxid:2"))).skip.unwrap().contains("depth"));
        assert_eq!(inspect(&sample(Some("urn:mpeg:hevc:2015:auxid:1"))).skip, None, "alpha is fine");
    }
}
