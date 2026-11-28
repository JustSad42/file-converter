# File Converter

Convert and compress images, videos, audio and PDFs on Windows. Drag files in, pick a format, done.
Your originals are never changed.

![File Converter after converting five pictures to WebP](docs/screenshots/convert-done.webp)

## Download

**[Download the latest version](https://github.com/JustSad42/file-converter/releases/latest)**: get the
`FileConverter-Setup-x.y.z.exe` file under *Assets*.

Needs Windows 10 or 11 (64-bit). No administrator rights needed. Once installed, the app updates itself.

## Install

1. Double-click `FileConverter-Setup-x.y.z.exe`.
2. Windows may show **"Windows protected your PC"**. This appears for any new app from a small publisher:
   click **More info**, then **Run anyway**.
3. Click **Next** until it's installed.

Open it from the Start menu, or right-click any picture, video, audio or PDF file and choose
**Show more options → File Converter**.

The first time you convert audio or video, it asks to download FFmpeg (a free helper, about 110 MB, one time).

## What it does

- **Images:** JPG, PNG, WebP, AVIF, HEIC, GIF, BMP, TIFF, ICO, PDF. Compress, resize, "keep under X KB",
  remove GPS data, watermark, optional crop/rotate/flip.
- **Video:** change format (MP4, MKV, MOV, WebM, AVI) without re-encoding, trim, rotate, join clips,
  extract audio, make GIFs, shrink to a size limit for sharing.
- **Audio:** MP3, M4A, WAV, FLAC, OGG, Opus. Even out volume, trim, join.
- **PDF:** pages to pictures, compress, merge.
- **Extras:** paste from the clipboard, a clipboard hotkey, presets, watch folder, history with undo.

| Video: change format without re-encoding | History with undo |
| --- | --- |
| ![Video options](docs/screenshots/video-options.png) | ![History of conversions](docs/screenshots/history.png) |

To remove it: Settings → Apps → Installed apps → File Converter → Uninstall.

## Source

The app is written in Rust (`rust/`). Build notes are in [DEVELOPING.md](DEVELOPING.md).
