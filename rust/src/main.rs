//! File Converter - convert and compress images, video, audio and PDFs on Windows.
//!
//!     FileConverter [files...]                     open the app (adds files)
//!     FileConverter --quick ACTION [files...]      right-click quick action
//!     FileConverter --preset "Name" [files...]     right-click preset
//!     FileConverter --background                   start in the tray (watch folder / hotkey)
//!     FileConverter --register | --unregister      add/remove the Explorer menu
//!     FileConverter --selftest [report.txt]        check the packaged app (used by build.ps1)

#![cfg_attr(windows, windows_subsystem = "windows")]
#![cfg_attr(target_os = "macos", allow(dead_code))]

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
fn main() -> eframe::Result {
    macos::run()
}

#[cfg(not(any(windows, target_os = "macos")))]
compile_error!("File Converter supports Windows and macOS.");

#[cfg(windows)]
mod archive;
#[cfg(windows)]
mod clip;
#[cfg(windows)]
mod dupes;
mod formats;
#[cfg(windows)]
mod heic;
mod history;
mod images;
#[cfg(windows)]
mod ipc;
mod jobs;
#[cfg(windows)]
mod jxl;
mod media;
#[cfg(windows)]
mod net;
mod pdf;
mod settings;
#[cfg(windows)]
mod shell;
#[cfg(windows)]
mod toast;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod updater;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod ziparch;
#[cfg(windows)]
mod wic;
#[cfg(windows)]
mod winutil;

#[cfg(windows)]
use std::path::PathBuf;

#[cfg(windows)]
use ui::main_window::{Inbox, MainApp, Msg};
#[cfg(windows)]
use ui::quick::{quick_for, QuickApp};

#[cfg(windows)]
fn log_error(text: &str) {
    let dir = settings::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("error.log")) {
        let _ = writeln!(f, "{} {text}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

#[cfg(windows)]
fn md5ish(s: &str) -> String {
    // stable short id for a preset's pipe name (FNV-1a)
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")[..10].to_string()
}

#[cfg(windows)]
fn selftest(out: PathBuf) {
    let mut lines = vec![];
    let dir = std::env::temp_dir().join(format!("fc-selftest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("test.png");
    let img = image::RgbaImage::from_fn(320, 240, |x, y| image::Rgba([x as u8, y as u8, 128, 255]));
    let mut check = |name: &str, ok: Result<(), String>| {
        lines.push(match ok {
            Ok(()) => format!("ok   {name}"),
            Err(e) => format!("FAIL {name}: {e}"),
        })
    };
    check("write png", img.save(&src).map_err(|e| e.to_string()));
    for fmt in ["jpg", "png", "webp", "avif", "gif", "bmp", "tiff", "ico", "pdf"] {
        let o = settings::ImageOptions { fmt: fmt.into(), ..Default::default() };
        check(&format!("image -> {fmt}"), images::convert_image(&src, Some(&dir), &o, None, None).map(|_| ()));
    }
    check("heic via Windows", images::convert_image(&src, Some(&dir), &settings::ImageOptions { fmt: "heic".into(), ..Default::default() }, None, None).map(|_| ()).or_else(|e| if e.contains("Microsoft Store") { Ok(()) } else { Err(e) }));
    let pdf_path = dir.join("test.pdf");
    let pdfs: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "pdf")).collect();
    if let Some(p) = pdfs.first() {
        let _ = std::fs::copy(p, &pdf_path);
        check("pdf -> png pages", pdf::to_images(&pdf_path, Some(&dir), &settings::PdfOptions::default(), Some("pages"), &|_| {}).map(|_| ()));
    }
    lines.push(format!("ok   ffmpeg found: {}", media::find_ffmpeg().is_some()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::write(out, lines.join("\n"));
}

#[cfg(windows)]
fn main() {
    std::panic::set_hook(Box::new(|info| log_error(&format!("panic: {info}"))));
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--register") => {
            if let Err(e) = shell::install(&settings::Settings::load().presets) {
                log_error(&format!("register: {e}"));
            }
            return;
        }
        Some("--unregister") => return shell::uninstall(true),
        Some("--selftest") => return selftest(args.get(1).map(PathBuf::from).unwrap_or_else(|| "selftest.txt".into())),
        _ => {}
    }
    // lets the installer see that the app is running (Inno Setup AppMutex)
    unsafe {
        let name = winutil::wide("FileConverterAppMutex");
        let _ = windows::Win32::System::Threading::CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr()));
    }

    let (mut quick, mut preset, mut background) = (None, None, false);
    let mut rest: &[String] = &args;
    if args.len() >= 2 && args[0] == "--quick" {
        quick = Some(args[1].clone());
        rest = &args[2..];
    } else if args.len() >= 2 && args[0] == "--preset" {
        preset = Some(args[1].clone());
        rest = &args[2..];
    } else if args.first().map(String::as_str) == Some("--background") {
        background = true;
        rest = &args[1..];
    }
    // fileconverter:report etc. come from the notification buttons; passed on as they are
    let files: Vec<PathBuf> = rest
        .iter()
        .map(|a| if toast::parse_link(a).is_some() { PathBuf::from(a) } else { std::path::absolute(a).unwrap_or_else(|_| PathBuf::from(a)) })
        .collect();
    let file_strs: Vec<String> = files.iter().map(|f| f.to_string_lossy().into_owned()).collect();
    let channel = match (&quick, &preset) {
        (Some(a), _) => format!("quick-{a}"),
        (_, Some(p)) => format!("preset-{}", md5ish(p)),
        _ => "main".into(),
    };
    let Some(listener) = ipc::claim(&channel, &file_strs) else {
        return; // files handed to the window that's already open
    };
    let inbox = Inbox::default();

    let result = if quick.is_some() || preset.is_some() {
        let Some((title, kinds, s)) = quick_for(quick.as_deref(), preset.as_deref()) else {
            ui::Hwnd(0).warn(&format!("The preset “{}” no longer exists.", preset.or(quick).unwrap_or_default()));
            return;
        };
        let opts = ui::native_options(&format!("{title} - File Converter"), [880.0, 420.0], [560.0, 300.0], true, false);
        let inbox2 = inbox.clone();
        eframe::run_native(
            "File Converter Quick",
            opts,
            Box::new(move |cc| {
                let ctx = cc.egui_ctx.clone();
                let ib = inbox2.clone();
                ipc::serve(listener, move |f| {
                    ib.push(Msg::Files(f));
                    ctx.request_repaint();
                });
                Ok(Box::new(QuickApp::new(cc, title, kinds, s, files, inbox2)))
            }),
        )
    } else {
        let opts = ui::native_options("File Converter", [1220.0, 820.0], [1000.0, 660.0], !background, true);
        let inbox2 = inbox.clone();
        eframe::run_native(
            "File Converter",
            opts,
            Box::new(move |cc| {
                let ctx = cc.egui_ctx.clone();
                let ib = inbox2.clone();
                ipc::serve(listener, move |f| {
                    ib.push(Msg::Files(f));
                    ctx.request_repaint();
                });
                Ok(Box::new(MainApp::new(cc, files, background, inbox2)))
            }),
        )
    };
    if let Err(e) = result {
        log_error(&format!("window: {e}"));
        ui::Hwnd(0).warn(&format!("File Converter couldn't open its window:\n\n{e}\n\nDetails saved to {}", settings::config_dir().join("error.log").display()));
    }
}
