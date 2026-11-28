//! Windows' own codecs and PDF renderer (WinRT): HEIC/AVIF/other images the `image` crate can't
//! read, saving HEIC, and rendering PDF pages. Nothing extra to ship; Windows already has them.

use std::path::Path;

use image::RgbaImage;
use windows::core::{Interface, HSTRING};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Foundation::{IPropertyValue, PropertyType, PropertyValue};
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapPixelFormat, BitmapPropertySet, BitmapTransform,
    BitmapTypedValue, ColorManagementMode, ExifOrientationMode,
};
use windows::Storage::Streams::{DataReader, DataWriter, IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Storage::{FileAccessMode, StorageFile};

type Result<T> = std::result::Result<T, String>;

fn init_thread() {
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
    }
}

/// Windows' file API wants a full path with backslashes.
pub fn win_path(p: &Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().replace('/', "\\")
}

fn e(err: windows::core::Error) -> String {
    err.message().to_string()
}

fn decode_stream(stream: &IRandomAccessStream) -> Result<RgbaImage> {
    decode_stream_with(stream, ColorManagementMode::ColorManageToSRgb)
}

fn decode_stream_with(stream: &IRandomAccessStream, colour: ColorManagementMode) -> Result<RgbaImage> {
    let decoder = BitmapDecoder::CreateAsync(stream).and_then(|a| a.get()).map_err(e)?;
    let data = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &BitmapTransform::new().map_err(e)?,
            ExifOrientationMode::RespectExifOrientation,
            colour,
        )
        .and_then(|a| a.get())
        .map_err(e)?;
    let w = decoder.OrientedPixelWidth().map_err(e)?;
    let h = decoder.OrientedPixelHeight().map_err(e)?;
    let px = data.DetachPixelData().map_err(e)?.to_vec();
    RgbaImage::from_raw(w, h, px).ok_or_else(|| "unexpected pixel data".to_string())
}

pub fn decode(path: &Path) -> Result<RgbaImage> {
    init_thread();
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(win_path(path))).and_then(|a| a.get()).map_err(e)?;
    let stream = file.OpenAsync(FileAccessMode::Read).and_then(|a| a.get()).map_err(e)?;
    let out = decode_stream(&stream);
    let _ = stream.Close();
    out
}

/// Decode a small upright copy (longest side about `max` pixels; JPEGs shrink while decoding, so this is
/// quick even for big photos). Returns (picture, full width, full height).
pub fn decode_scaled(path: &Path, max: u32) -> Result<(RgbaImage, u32, u32)> {
    init_thread();
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(win_path(path))).and_then(|a| a.get()).map_err(e)?;
    let stream = file.OpenAsync(FileAccessMode::Read).and_then(|a| a.get()).map_err(e)?;
    let out = (|| {
        let decoder = BitmapDecoder::CreateAsync(&stream).and_then(|a| a.get()).map_err(e)?;
        let (pw, ph) = (decoder.PixelWidth().map_err(e)?, decoder.PixelHeight().map_err(e)?);
        let (ow, oh) = (decoder.OrientedPixelWidth().map_err(e)?, decoder.OrientedPixelHeight().map_err(e)?);
        let s = (max as f64 / pw.max(ph).max(1) as f64).min(1.0);
        let (sw, sh) = (((pw as f64 * s).round() as u32).max(1), ((ph as f64 * s).round() as u32).max(1));
        let t = BitmapTransform::new().map_err(e)?;
        t.SetScaledWidth(sw).map_err(e)?;
        t.SetScaledHeight(sh).map_err(e)?;
        t.SetInterpolationMode(windows::Graphics::Imaging::BitmapInterpolationMode::Fant).map_err(e)?;
        let data = decoder
            .GetPixelDataTransformedAsync(BitmapPixelFormat::Rgba8, BitmapAlphaMode::Straight, &t, ExifOrientationMode::RespectExifOrientation, ColorManagementMode::ColorManageToSRgb)
            .and_then(|a| a.get())
            .map_err(e)?;
        let px = data.DetachPixelData().map_err(e)?.to_vec();
        let (w, h) = if ow == pw && oh == ph { (sw, sh) } else { (sh, sw) }; // turned upright
        let img = RgbaImage::from_raw(w, h, px).ok_or_else(|| "unexpected pixel data".to_string())?;
        Ok((img, ow, oh))
    })();
    let _ = stream.Close();
    out
}

/// Decode upright but without converting the colours (for keeping a wide-gamut profile alongside).
pub fn decode_unmanaged(path: &Path) -> Result<RgbaImage> {
    init_thread();
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(win_path(path))).and_then(|a| a.get()).map_err(e)?;
    let stream = file.OpenAsync(FileAccessMode::Read).and_then(|a| a.get()).map_err(e)?;
    let out = decode_stream_with(&stream, ColorManagementMode::DoNotColorManage);
    let _ = stream.Close();
    out
}

fn stream_from(data: &[u8]) -> Result<InMemoryRandomAccessStream> {
    let stream = InMemoryRandomAccessStream::new().map_err(e)?;
    let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0).map_err(e)?).map_err(e)?;
    writer.WriteBytes(data).map_err(e)?;
    writer.StoreAsync().and_then(|a| a.get()).map_err(e)?;
    writer.FlushAsync().and_then(|a| a.get()).map_err(e)?;
    let _ = writer.DetachStream();
    stream.Seek(0).map_err(e)?;
    Ok(stream)
}

fn bytes_of(stream: &InMemoryRandomAccessStream) -> Result<Vec<u8>> {
    let size = stream.Size().map_err(e)? as u32;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0).map_err(e)?).map_err(e)?;
    reader.LoadAsync(size).and_then(|a| a.get()).map_err(e)?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).map_err(e)?;
    let _ = reader.DetachStream();
    Ok(buf)
}

pub fn decode_bytes(data: &[u8]) -> Result<RgbaImage> {
    init_thread();
    let stream = stream_from(data)?;
    decode_stream(&stream.cast::<IRandomAccessStream>().map_err(e)?)
}

/// Save as HEIC with Windows' HEIF encoder (needs Microsoft's HEVC Video Extensions).
pub fn encode_heic(img: &RgbaImage, quality: i64) -> Result<Vec<u8>> {
    init_thread();
    let fail = |_| {
        "Saving HEIC needs Microsoft's “HEIF Image Extensions” and “HEVC Video Extensions” (Microsoft Store). \
         Pick WebP or AVIF for a similar small size."
            .to_string()
    };
    let stream = InMemoryRandomAccessStream::new().map_err(e)?;
    let id = BitmapEncoder::HeifEncoderId().map_err(fail)?;
    let props = BitmapPropertySet::new().map_err(e)?;
    let q = PropertyValue::CreateSingle(quality.clamp(1, 100) as f32 / 100.0).map_err(e)?;
    let typed = BitmapTypedValue::Create(&q, PropertyType::Single).map_err(e)?;
    props.Insert(&HSTRING::from("ImageQuality"), &typed).map_err(e)?;
    let encoder = BitmapEncoder::CreateWithEncodingOptionsAsync(id, &stream, &props)
        .and_then(|a| a.get())
        .map_err(fail)?;
    encoder
        .SetPixelData(BitmapPixelFormat::Rgba8, BitmapAlphaMode::Straight, img.width(), img.height(), 96.0, 96.0, img.as_raw())
        .map_err(e)?;
    encoder.FlushAsync().and_then(|a| a.get()).map_err(fail)?;
    let data = bytes_of(&stream)?;
    if data.is_empty() {
        return Err(fail(windows::core::Error::empty()));
    }
    let _ = IPropertyValue::IID; // keep the import used on every feature combination
    Ok(data)
}

/// Render each page of a PDF at `dpi` and hand it to `each(page index, page count, picture)`.
pub fn render_pdf(path: &Path, dpi: f64, each: &mut dyn FnMut(usize, usize, RgbaImage) -> Result<()>) -> Result<()> {
    init_thread();
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(win_path(path))).and_then(|a| a.get()).map_err(e)?;
    let doc = PdfDocument::LoadFromFileAsync(&file)
        .and_then(|a| a.get())
        .map_err(|err| format!("Can't open this PDF (it may be damaged or password-protected): {}", e(err)))?;
    let n = doc.PageCount().map_err(e)? as usize;
    if n == 0 {
        return Err("This PDF has no pages.".into());
    }
    for i in 0..n {
        let page = doc.GetPage(i as u32).map_err(e)?;
        let size = page.Size().map_err(e)?; // in DIPs (1/96 inch)
        let opts = PdfPageRenderOptions::new().map_err(e)?;
        let w = ((size.Width as f64 * dpi / 96.0).round() as u32).clamp(1, 20000);
        let h = ((size.Height as f64 * dpi / 96.0).round() as u32).clamp(1, 20000);
        opts.SetDestinationWidth(w).map_err(e)?;
        opts.SetDestinationHeight(h).map_err(e)?;
        let stream = InMemoryRandomAccessStream::new().map_err(e)?;
        page.RenderWithOptionsToStreamAsync(&stream, &opts).and_then(|a| a.get()).map_err(e)?;
        let png = bytes_of(&stream)?;
        let _ = page.Close();
        let img = image::load_from_memory(&png).map_err(|e| e.to_string())?.to_rgba8();
        each(i, n, img)?;
    }
    Ok(())
}
