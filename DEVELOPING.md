# File Converter

## macOS preview (Apple silicon)

The preview uses the shared conversion engine for drag-and-drop image, audio, and video conversion, plus PDF compression and merging. Install FFmpeg with `brew install ffmpeg` for audio and video. The app finds both FFmpeg and FFprobe in the standard Homebrew location when launched from Finder. HEIC input uses macOS Image I/O. The preview keeps the originals and uses a separate macOS app window.

Build on Apple silicon with a Rust toolchain and Xcode command line tools:

```sh
cargo test --locked --manifest-path rust/Cargo.toml
cargo build --release --locked --manifest-path rust/Cargo.toml
bash scripts/package-macos.sh
```

The **File Converter macOS** workflow builds the same test DMG as an Actions artifact. For a public release, publish the Windows release with the existing script, then run the macOS workflow on the matching version tag with **publish** enabled. Configure the repository with these Actions secrets:

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE` | Base64-encoded Developer ID Application certificate and private key exported as a PKCS#12 file |
| `MACOS_CERTIFICATE_PASSWORD` | Password for the PKCS#12 file |
| `MACOS_SIGNING_IDENTITY` | Developer ID Application signing identity |
| `MACOS_NOTARY_KEY` | Base64-encoded App Store Connect team API private key |
| `MACOS_NOTARY_KEY_ID` | App Store Connect API key ID |
| `MACOS_NOTARY_ISSUER` | App Store Connect issuer ID |

The publish job signs the app and disk image, waits for Apple notarization, staples the ticket, and uploads the DMG to the existing release.

Convert and compress images, videos and audio on Windows. Your originals are never changed
(unless you tick "Move originals to the Recycle Bin").

## Rust version (4.0, current)

Version 4 is a rewrite in Rust, in the **`rust`** folder: one 20 MB exe, no Python or Qt. Same features, same
`settings.json` and `history.json` (so presets and history carry over), same installer and update channel.

**Measured** on this PC (window open, no files):

| | Rust (4.0) | Python + Qt (3.0.2) |
|---|---|---|
| Window appears (warm start) | ~35 ms | ~460 ms |
| Extra right-click process hands off its file | ~80 ms | ~150 ms |
| Memory | ~80 MB | ~100 MB |
| Installer | 7.4 MB | 39.7 MB |

Under the hood: egui for the window; the `image` crate, libwebp, rav1e (AVIF) and Windows' own codecs (HEIC)
for pictures; Windows' built-in PDF renderer for page images and lopdf for compress/merge; FFmpeg as before.

Differences from 3.0: the trim window shows a still frame at the slider position instead of playing the video
(no sound); animated images can't be saved as animated AVIF (first frame only); finished files can't be dragged out
of the list (use right-click → Copy converted file, then paste); pictures dragged straight out of a browser aren't
accepted (copy and paste them instead). HEIC uses Windows' HEIF/HEVC extensions; without them the app says which
one to install from the Microsoft Store.

### Archive compression (4.1)

**📦 Archive** in the header: pick folders you keep, and File Converter shrinks everything in them in place.
Videos (H.264, MPEG-2, WMV, Motion JPEG…) become AV1 on the graphics card (NVENC; SVT-AV1 on the processor otherwise),
with sound and subtitles copied unchanged. JPEG photos become AVIF (quality 80, EXIF kept). PNG/BMP/TIFF become
lossless WebP, checked pixel for pixel. WAV/AIFF become FLAC, and PDFs are compressed.

- **Scan first:** shows what it found, the estimated saving and time. Nothing changes until you press Start.
- **Safe:** each new file is checked before it replaces anything (it decodes to the end, has the same length and the
  same audio tracks). It's kept only if it's at least 10% smaller. Already-efficient files (HEVC/AV1/VP9, HEIC/AVIF/WebP)
  are skipped, and so are editing formats, motion/HDR photos, photos with ratings or keywords, wide-gamut photos,
  16-bit images and OneDrive online-only files.
- **Originals** go to the Recycle Bin. Where the Bin would delete them for good (network/USB drives, a Bin that's off,
  files bigger than the Bin), they go to an `_Originals (File Converter)` folder instead. **Undo last run** puts them back.
- **Remembers** what it has done (`%LOCALAPPDATA%\FileConverter\archive-index.json`), so re-runs only look at new files.
- **Automatic:** it can run by itself after N idle minutes, optionally only between set hours. It pauses (freezes
  FFmpeg) as soon as you touch the PC or start a game. Needs File Converter in the tray (start with Windows).
- **Report** per type and folder, with everything skipped and why: `%APPDATA%\FileConverter\Archive reports`.
- Measured on an RTX 4080: 1080p H.264 encodes at about 9× real time. A 12 MP photo takes about 2.4 s using every core
  (photo and video work share the CPU at below-normal priority).

**New in 4.2:**

- **Two videos at once** on NVIDIA cards (measured: 1.5× the throughput of one at a time on an RTX 4080). Decoding
  stays on the processor: decoding on the graphics card as well was measured *slower*.
- **Quality check:** every new video is scored against the original with VMAF (100 = identical; targets: Best 95,
  High 93, Smaller 90). Below target it's encoded again 4 steps higher, up to twice; if it still falls short the
  original is kept. Long videos are scored on four 5-second stretches (within 0.1 of the full score, a third of the
  time). Needs an FFmpeg with libvmaf; skipped with a note otherwise. Scores are in the report.
- **JPEG XL for photos** (choice of AVIF / JPEG XL / JPEG XL lossless). Lossless repacks the JPEG ~20% smaller and is
  proven to turn back into the identical file, byte for byte; lossy JPEG XL q80 was ~89% smaller on a 2 MB camera
  photo in 0.6 s. Uses the official libjxl 0.13 tools (cjxl/djxl, ~9 MB), downloaded on first use into
  `%LOCALAPPDATA%\FileConverter\jxl` and checked against a fixed SHA-256. Windows 11 shows .jxl with Microsoft's free
  "JPEG XL Image Extension".
- **Find duplicates…**: files with identical contents (size → first/last 64 KB → full SHA-256; hard links don't count),
  pick which copy to keep, the rest go to the Recycle Bin. **Undo last run** brings them back.

**New in 4.3:**

- **👁 Preview** on the scan results: compress one photo (or a 6-second video sample, with its VMAF score and the
  full size projected) with the current settings and compare it side by side with the original, fit or at 100%.
  Change the quality right there; "Try another file" steps through the biggest ones. Nothing is changed.
- **Similar photos…**: burst shots and resized/re-saved copies of the same photo, found by a perceptual fingerprint
  (64-bit DCT hash of a small grey copy, ≤ 8 bits apart, same shape). Thumbnails, the best one (most pixels, then
  sharpest) ticked to keep, tick any others too; the rest go to the Recycle Bin.
- **Tray progress:** the tray tooltip shows "Archive: 34% · 12 GB saved" and the tray menu has Pause/Resume.
- **🕘 History:** every run (compression, duplicates, similar photos) with what it saved, a total, its report,
  and Undo for *any* run, not only the last.
- **Opus for music:** lossless audio (WAV, AIFF, FLAC, ALAC) → Opus 160 kbit/s (about 10× smaller than FLAC),
  tags and cover art kept (the cover goes in the standard `METADATA_BLOCK_PICTURE` tag). MP3/AAC are left alone.
- **iPhone photos (HEIC) → JPEG XL**, so they open without the paid HEVC extension. EXIF and the Display P3 colour
  profile are carried over; replaced only when the JPEG XL isn't bigger. HDR photos (gain maps), portraits with
  depth maps, 10-bit pictures and bursts are left alone — on recent iPhones that's most photos.

**New in 4.4:**

- **Screen recordings** (Snipping Tool, Game Bar, OBS, ShadowPlay, ShareX, Bandicam… recognised by name, folder and
  the recorder's tags) are encoded 8 quality steps lower with a 10-second keyframe interval: on a scrolling desktop
  clip that was ~6× smaller than normal settings with text still sharp (VMAF 95-96). The quality check still applies.
- **Black-and-white PDF scans → 1-bit:** scanned text pages are thresholded (Otsu) and stored as CCITT Group 4,
  the way scanners and fax machines do; pages with real grey or colour stay JPEG.
- **Photos inside ZIP files** (off by default): the ZIP is rebuilt with its JPEG/PNG/BMP/TIFF pictures compressed;
  every other entry is copied across still compressed, and the new ZIP is read back in full (every checksum) before
  it replaces the old one. Password-protected ZIPs are left alone. RAR can't be done (no free tool can write RAR)
  and 7z would mean unpacking everything, so both are skipped.
- **Drop a folder** on 📦 Archive (or on the open Archive window) to scan it once without adding it to the list.
- **Where the space goes:** the scan shows a bar per folder split into videos/photos/audio/documents/archives/other,
  with what compressing would free.
- **Estimated vs actual:** the report and the finished screen compare the predicted and real savings and time per
  type, and later scans adjust their estimates from what past runs achieved (`archive-learn.json`, older runs
  counting less).
- **Finished notification with buttons:** Open report / Undo… (a Windows notification; the buttons use a
  `fileconverter:` link registered for the current user, removed by the uninstaller).
- **Keyboard:** Enter scans / starts / finishes / moves duplicates, Space pauses, ←/→ steps through previews,
  K keeps or un-keeps the similar photo under the mouse.

**New in 4.5:**

- **Change the video codec** (Video tab → Video codec: Keep / H.264 / H.265 / AV1, quality Best / High / Smaller):
  re-encodes on the graphics card when it can (NVENC / AMF / Quick Sync, checked that it really runs), otherwise on
  the processor (x264 / x265 / SVT-AV1). Videos already in that codec are only copied into the new format. H.264 is
  always 8-bit so it plays everywhere; H.265 and AV1 keep 10-bit videos 10-bit. At High, measured VMAF ≈ 96 for all
  three. Sound and subtitles are copied (converted only when the format needs it). New files are named
  `clip_h264.mp4` / `clip_h265.mp4` / `clip_av1.mkv`. Right-click menu: **Convert to H.264 (plays everywhere)**.

**New in 4.6:**

- **Audio tracks** in the video editor (double-click a video, or "✂ Trim, rotate, audio tracks…"): every track with
  its codec, channels, sample rate, bitrate, language and name. Keep or remove tracks, reorder them (▲▼), set the
  language and name, pick the default track, and ▶ listen to 15 seconds of any track. Tracks are copied as they are
  (no quality loss), in MKV, MP4 and MOV; extracting audio takes the first kept track.
- **Use for all videos:** applies that track choice to every video in the list with the same number of audio
  tracks (others keep theirs, with a note). It's saved with the Video settings, so presets and their right-click
  entries keep it too; the Video tab shows it with ✕ to stop using it.
- Fixed: optional settings (like that track choice) were dropped when settings were loaded.

Tests that use the real FFmpeg/GPU: `cargo test --release -- --ignored e2e pause_resume quality_retry jxl_photos opus_music preview_files screen_zip_learn codec_round_trip audio_track_editing real_bin`
(`real_bin` uses the real Recycle Bin).

**Build:** `powershell -ExecutionPolicy Bypass -File build.ps1` (needs Rust and the Visual Studio C++ build tools;
it installs NASM if missing, for the faster AVIF encoder).
It builds `rust\target\release\FileConverter.exe`, self-tests it, and makes `dist\FileConverter-Setup-<version>.exe`
from `dist\rust`. Bump `version` in `rust\Cargo.toml` for a release. Tests: `cargo test` in `rust`.

## Install / share

**Send this one file:** `dist\FileConverter-Setup-<version>.exe`, plus `dist\How to install File Converter.txt` if helpful.
It installs per user (no admin prompt) to `%LOCALAPPDATA%\Programs\File Converter`, adds a Start Menu entry and
(optionally) the Explorer right-click menu, and appears in *Settings → Apps* for uninstalling.

- **FFmpeg** (for audio/video) isn't in the installer. The first time it's needed, the app offers a one-time download
  (official "essentials" build from GitHub, SHA-256 verified, saved in `%LOCALAPPDATA%\FileConverter`).
- **"Windows protected your PC"**: the installer isn't code-signed, so SmartScreen warns on first run
  (More info → Run anyway).

The old Python + Qt version (3.x) was removed; it is in the 3.0.2 installer and in this README's history.

## Use

- **App:** drag in files or folders (or a picture straight out of a browser), or press **Ctrl+V** / **📋 Paste** to add
  copied files, a copied picture or a screenshot. If something usable is already on your clipboard, a bar above the list
  offers to add it. Pick a format, press **Convert** (Ctrl+Enter).
- **Paste the result:** tick *Copy the results to the clipboard when done* and the converted files are ready to paste
  (Ctrl+V) into a chat, email, document or folder; a single picture also pastes as an image (Paint, Word…). Or
  right-click a finished row → *Copy converted file*. Works for right-click conversions too.
- **Right-click:** select files in Explorer → *Show more options* (or Shift+F10) → **File Converter** → pick an action or one of your ★ presets.

## Features

| | |
|---|---|
| **Images** | JPG, PNG, WebP, AVIF, HEIC, GIF, BMP, TIFF, ICO, PDF. Quality slider, max width/height, "keep under X KB", strip GPS/EXIF, PNG colour reduction, combine into one PDF, animated GIF ↔ WebP/APNG |
| **Live preview** | Side-by-side original vs. converted with the real output size, zoom to 100%/200%. The Images panel also shows a size estimate for the selected image as you change settings |
| **Video: change format** | MP4, MKV, MOV, WebM, AVI, or Keep. **No re-encoding**: the video is copied as-is (seconds, no quality loss). Audio is converted only if the new format can't hold it. Subtitles kept where supported |
| **Video: trim & rotate** | Double-click a video: built-in player, set start/end, rotate left/right. Lossless (cuts land on the nearest keyframe; rotation is stored as MP4/MOV orientation) |
| **Video: join** | Join clips end to end with no re-encoding (same camera/settings). Order with Alt+Up/Down |
| **Video: shrink for sharing** | Opt-in "make each video smaller than X MB" (e.g. 10 MB for Discord). Two-pass encode that lands just under the limit. *This is the one video option that re-encodes* |
| **Video → audio / GIF** | Extract the original soundtrack untouched, or as MP3/M4A/WAV/FLAC. Animated GIF with fps/width |
| **Audio** | MP3, M4A, WAV, FLAC, OGG, Opus with bitrate choice |
| **Presets** | Save any combination of settings (e.g. "Email photos: JPG, 1920px, under 500 KB"). They appear in the app and in the right-click menu. Four are included |
| **Watch folder** | Settings → Watch folder: new files in a folder (e.g. Screenshots) are converted automatically into a `Converted` subfolder. Runs from the tray; optional start with Windows |
| **Picture edits (optional)** | Right-click a picture → *Crop / rotate / flip…*: drag a crop box (free or 1:1, 4:3, 16:9, 9:16, 4:5…), rotate, flip. Skip it and nothing changes |
| **Watermark** | Text or a logo on every image: position (corners, centre, repeated), opacity, size |
| **PDF tools** | PDF pages → PNG/JPG (72/150/300 dpi), compress PDFs (re-compresses the pictures inside), merge PDFs |
| **Audio tools** | Even out volume (−16 LUFS), trim (double-click a file), join audio files into one (any mix of formats) |
| **Clipboard hotkey** | Copy a picture or files anywhere, press **Win+Alt+V** (changeable), paste the converted result. Works from the tray without opening the app |
| **Drag results out** | Drag finished files from the list straight into Explorer, Discord, email, Word… |
| **Naming & folders** | Name pattern (`{name}_web`, `holiday-{nn}`, `{date} {name}`…), optional subfolder, recent output folders, a different format per file (right-click → *Convert this file to*) |
| **History & undo** | 🕘 History: past conversions; open/copy results, undo a file or a whole batch (results go to the Recycle Bin, recycled originals come back) |
| **Updates** | Checks GitHub Releases daily and updates itself in a few seconds (set `UPDATE_REPO`, publish with `publish.ps1`) |
| **Quality of life** | Keeps original file dates; optional Recycle Bin for originals; Windows notification + taskbar progress for long batches; light/dark theme; never overwrites (adds ` (1)`) |

Settings: `%APPDATA%\FileConverter\settings.json`. Errors are logged to `%APPDATA%\FileConverter\error.log`.

## Files

- `rust/`: the app (Rust, egui)
- `build.ps1` + `installer.iss` → `dist\FileConverter-Setup-<version>.exe`
