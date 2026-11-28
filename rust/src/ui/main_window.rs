//! The main converter window, plus what runs alongside it: tray icon, clipboard hotkey,
//! watch folder, update check, and files handed over by later launches.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, Key, Margin, Modifiers, RichText, Stroke, Ui, Vec2, ViewportCommand};

use crate::clip::{self, Payload};
use crate::formats::{
    file_name, human_size, pct_text, plural, render_name, Kind, AUDIO_OUT, IMAGE_OUT, NAME_TOKENS, PDF_OUT, VIDEO_AUDIO_OUT, VIDEO_OUT,
};
use crate::jobs::{make_jobs, summary, Event, Job, Runner, Status};
use crate::settings::{ImageOptions, Settings};
use crate::tray::{hotkey_label, MenuItem, Tray, TrayEvent};
use crate::ui::dialogs::{Download, HistoryDialog, ImageEditDialog, Outcome, PreviewWindow, SavePresetDialog, SettingsDialog, SettingsResult, TrimDialog};
use crate::archive::Archive;
use crate::ui::archive::ArchiveDialog;
use crate::ui::table::{JobList, TableEvent};
use crate::ui::{bold, card, chips, combo, ghost, hint, info_box, muted, num, num_edit, pal, primary, primary_small, section, texture, Hwnd, Taskbar};
use crate::watch::WatchService;
use crate::{images, media, shell, updater, winutil};

fn hints(table: &[(&str, &str)], key: &str) -> String {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()).unwrap_or_default()
}

const IMAGE_HINTS: &[(&str, &str)] = &[
    ("same", "Keeps each file's format and makes it smaller. Originals are untouched."),
    ("jpg", "Best for photos. Small and opens everywhere. No transparency."),
    ("png", "Lossless and keeps transparency. Great for screenshots and graphics."),
    ("webp", "Modern web format, about 30% smaller than JPG. Keeps transparency."),
    ("avif", "Smallest files at the same quality. Some older apps can't open it."),
    ("heic", "iPhone photo format. Small, but limited support on Windows and the web."),
    ("gif", "256 colours. For simple graphics and animations, not photos."),
    ("bmp", "Uncompressed and very large. Only for old software."),
    ("tiff", "Lossless. For printing, scanning and archiving."),
    ("ico", "Windows icon, with every size from 16 to 256 px."),
    ("pdf", "One PDF per image, or combine them all into one document."),
];
const VIDEO_HINTS: &[(&str, &str)] = &[
    ("same", "Keeps the format. Use it with trim/rotate, or to remove audio."),
    ("mp4", "Works almost everywhere: editors, phones, browsers, social media."),
    ("mkv", "Holds any codec, extra audio tracks and subtitles. Most reliable choice."),
    ("mov", "Apple-friendly. Good for Final Cut, Premiere and DaVinci Resolve."),
    ("webm", "Web format. Only works if the video is already VP8, VP9 or AV1."),
    ("avi", "Legacy format for older software."),
    ("audio", "Copies the soundtrack exactly as it is, with no quality loss."),
    ("mp3", "Converts the soundtrack to MP3, which plays everywhere."),
    ("m4a", "Converts the soundtrack to AAC (.m4a)."),
    ("wav", "Uncompressed soundtrack. Large, but best for editing."),
    ("flac", "Lossless compressed soundtrack."),
    ("gif", "Animated GIF. This re-encodes, since a GIF can't hold video."),
];
const AUDIO_HINTS: &[(&str, &str)] = &[
    ("mp3", "Plays everywhere."),
    ("m4a", "AAC. Better quality than MP3 at the same size."),
    ("wav", "Uncompressed. Large files, best for editing."),
    ("flac", "Lossless. About half the size of WAV."),
    ("ogg", "Open-source format (Vorbis)."),
    ("opus", "Best quality at low bitrates. Great for voice."),
];
const PDF_HINTS: &[(&str, &str)] = &[
    ("png", "Saves every page as a PNG picture (sharp text, bigger files)."),
    ("jpg", "Saves every page as a JPG picture (smaller files, good for scans and photos)."),
    ("compress", "Makes the PDF smaller by re-compressing the pictures inside it. Text stays sharp."),
    ("merge", "Joins all PDFs in the list into one, in list order (reorder with Alt+Up/Down)."),
];

/// Messages from other threads (later launches, tray, hotkey) for the window to act on.
pub enum Msg {
    Files(Vec<String>),
    Tray(TrayEvent),
    Update(updater::UpdateInfo),
}

#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<Vec<Msg>>>);

impl Inbox {
    pub fn push(&self, m: Msg) {
        if let Ok(mut v) = self.0.lock() {
            v.push(m);
        }
    }

    pub fn take(&self) -> Vec<Msg> {
        self.0.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }
}

/// UI fields that don't map 1:1 onto a setting.
struct Form {
    i_w: String,
    i_h: String,
    target_on: bool,
    target: String,
    comp_on: bool,
    comp: String,
    out_custom: bool,
    out_dir: String,
    pattern: String,
    sub: String,
}

enum Pending {
    Convert,
    EditMedia(u64),
}

enum Dialog {
    None,
    Settings(SettingsDialog),
    SavePreset(SavePresetDialog),
    Trim(TrimDialog),
    ImageEdit(ImageEditDialog),
    History(HistoryDialog),
    Archive(ArchiveDialog),
    Ffmpeg(Download),
    Update(Download),
}

pub struct MainApp {
    s: Settings,
    form: Form,
    panel: Kind,
    list: JobList,
    runner: Runner,
    rx: Option<Receiver<Event>>,
    running: Vec<u64>,
    done_count: usize,
    media_progress: HashMap<u64, f32>,
    started_at: Instant,
    status: String,
    progress: f32,
    can_open: bool,
    // image size estimate
    est_text: String,
    est_key: Option<(u64, ImageOptions, images::ImageEdit)>,
    est_due: Option<Instant>,
    est_gen: u64,
    est_tx: std::sync::mpsc::Sender<(u64, String)>,
    est_rx: Receiver<(u64, String)>,
    // clipboard bar
    clip_seq: u32,
    clip_seen: HashSet<String>,
    clip_offer: Option<(String, String)>, // (description, signature)
    ctrl_v_down: bool,
    /// where the Archive button is (dropping a folder on it scans that folder once)
    archive_btn: Option<egui::Rect>,
    // presets
    preset_sel: String,
    // dialogs
    dialog: Dialog,
    preview: Option<PreviewWindow>,
    pending: Option<Pending>,
    // update banner
    update: Option<updater::UpdateInfo>,
    // controller
    hwnd: Hwnd,
    taskbar: Taskbar,
    tray: Option<Tray>,
    inbox: Inbox,
    watch: WatchService,
    archive: Archive,
    hotkey_active: String,
    hotkey_busy: Arc<AtomicBool>,
    told_tray: bool,
    quitting: bool,
    launched: Instant,
    update_checked: bool,
    logo: Option<egui::TextureHandle>,
    visible: bool,
}

impl MainApp {
    pub fn new(cc: &eframe::CreationContext<'_>, files: Vec<PathBuf>, background: bool, inbox: Inbox) -> Self {
        crate::ui::setup(&cc.egui_ctx);
        let hwnd = Hwnd(crate::ui::hwnd_of(cc));
        let s = Settings::load();
        let form = Form {
            i_w: if s.image.max_width > 0 { s.image.max_width.to_string() } else { String::new() },
            i_h: if s.image.max_height > 0 { s.image.max_height.to_string() } else { String::new() },
            target_on: s.image.target_kb > 0,
            target: if s.image.target_kb > 0 { s.image.target_kb.to_string() } else { "500".into() },
            comp_on: s.video.compress_mb > 0,
            comp: if s.video.compress_mb > 0 { s.video.compress_mb.to_string() } else { "10".into() },
            out_custom: !s.out_dir.is_empty(),
            out_dir: s.out_dir.clone(),
            pattern: if s.general.name_pattern == "{name}" { String::new() } else { s.general.name_pattern.clone() },
            sub: s.general.subfolder.clone(),
        };
        let ctx = cc.egui_ctx.clone();
        let inbox2 = inbox.clone();
        let tray = Tray::new("File Converter", true, move |e| {
            inbox2.push(Msg::Tray(e));
            ctx.request_repaint();
        });
        let notify_tray = tray;
        let watch = WatchService::new(move |title, text| {
            if Settings::load().general.notify {
                if let Some(t) = notify_tray {
                    t.notify(&title, &text);
                }
            }
        });
        let repaint_ctx = cc.egui_ctx.clone();
        let toast_tray = tray;
        let archive = Archive::new(
            move || repaint_ctx.request_repaint(),
            move |title, text, report| {
                if !crate::toast::show(title, text, report) {
                    if let Some(t) = toast_tray {
                        t.notify(title, text);
                    }
                }
            },
        );
        archive.start_scheduler();
        if let Some(t) = tray {
            // keep the tray's tooltip and menu in step with archive compression, window open or not
            let a = archive.clone();
            std::thread::spawn(move || {
                let mut last = String::new();
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    let st = a.snapshot();
                    let key = format!("{:?}{:?}", archive_tray_line(&st), st.phase);
                    if key != last {
                        compose_tray(t, &st);
                        last = key;
                    }
                }
            });
        }
        let (est_tx, est_rx) = channel();
        let logo = crate::ui::icon_rgba(80).map(|i| texture(&cc.egui_ctx, "logo", &i));
        let mut app = Self {
            s,
            form,
            panel: Kind::Image,
            list: JobList::default(),
            runner: Runner::default(),
            rx: None,
            running: vec![],
            done_count: 0,
            media_progress: HashMap::new(),
            started_at: Instant::now(),
            status: "Add files to get started.".into(),
            progress: 0.0,
            can_open: false,
            est_text: "Select an image to see its estimated size.".into(),
            est_key: None,
            est_due: None,
            est_gen: 0,
            est_tx,
            est_rx,
            clip_seq: 0,
            clip_seen: HashSet::new(),
            clip_offer: None,
            ctrl_v_down: false,
            archive_btn: None,
            preset_sel: String::new(),
            dialog: Dialog::None,
            preview: None,
            pending: None,
            update: None,
            taskbar: Taskbar::new(hwnd.0),
            hwnd,
            tray,
            inbox,
            watch,
            archive,
            hotkey_active: String::new(),
            hotkey_busy: Default::default(),
            told_tray: false,
            quitting: false,
            launched: Instant::now(),
            update_checked: false,
            logo,
            visible: !background,
        };
        app.settings_changed(true);
        if background && (app.watch.active() || !app.hotkey_active.is_empty()) {
            let what = if app.watch.active() {
                "watching your folder".to_string()
            } else {
                format!("ready ({} converts the clipboard)", hotkey_label(&app.hotkey_active))
            };
            app.notify("File Converter", &format!("Running in the tray, {what}."), false);
        } else if background {
            app.show_window(&cc.egui_ctx);
        }
        if !files.is_empty() {
            app.add_paths(&files);
        }
        // testing: open the trim / audio track editor for the first video
        if std::env::var_os("FILECONVERTER_TEST_EDIT").is_some() {
            app.edit_media(&cc.egui_ctx, None, Kind::Video);
        }
        // testing: open the Archive window (and scan / run) straight away
        if let Ok(v) = std::env::var("FILECONVERTER_TEST_ARCHIVE") {
            app.open_archive(&cc.egui_ctx);
            match v.as_str() {
                "scan" => app.archive.scan(app.s.archive.clone(), false, false),
                "run" => app.archive.scan(app.s.archive.clone(), false, true),
                "dupes" | "similar" | "history" => {
                    if let Dialog::Archive(d) = &mut app.dialog {
                        match v.as_str() {
                            "history" => d.open_history(),
                            _ => d.find_duplicates(v == "similar"),
                        }
                    }
                }
                d if d.starts_with("drop:") => {
                    if let Dialog::Archive(dlg) = &mut app.dialog {
                        dlg.pending_scan = Some(PathBuf::from(&d[5..]));
                    }
                }
                "preview_video" | "preview_photo" => {
                    if let Dialog::Archive(d) = &mut app.dialog {
                        d.auto_preview = Some(if v == "preview_video" { crate::archive::Action::Video } else { crate::archive::Action::Photo });
                    }
                    app.archive.scan(app.s.archive.clone(), false, false);
                }
                _ => {}
            }
        }
        app
    }

    // ================================================================= controller
    fn notify(&self, title: &str, text: &str, force: bool) {
        if force || Settings::load().general.notify {
            if let Some(t) = &self.tray {
                t.notify(title, text);
            }
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        if self.hwnd.0 != 0 {
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE};
                let h = windows::Win32::Foundation::HWND(self.hwnd.0 as *mut _);
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
        }
    }

    /// Re-apply watch folder and hotkey after the settings change.
    fn settings_changed(&mut self, first: bool) {
        self.watch.configure();
        let g = Settings::load().general;
        self.hotkey_active.clear();
        if let Some(t) = &self.tray {
            if t.set_hotkey(&g.hotkey) {
                self.hotkey_active = g.hotkey.clone();
            } else if !g.hotkey.is_empty() {
                let msg = format!("The clipboard hotkey {} is already used by another app. Pick a different one in Settings.", hotkey_label(&g.hotkey));
                if first {
                    self.notify("File Converter", &msg, false);
                } else {
                    self.hwnd.warn(&msg);
                }
            }
        }
        self.update_tray();
    }

    fn update_tray(&self) {
        let Some(t) = self.tray else { return };
        let mut lines = vec!["File Converter".to_string()];
        if let Some(f) = self.watch.folder() {
            lines.push(format!("{}: {}", if self.watch.paused() { "Paused" } else { "Watching" }, f.display()));
        }
        if !self.hotkey_active.is_empty() {
            lines.push(format!("{}: convert clipboard", hotkey_label(&self.hotkey_active)));
        }
        let mut items = vec![
            MenuItem { id: 1, label: "Open File Converter".into(), checked: false, separator_before: false },
            MenuItem {
                id: 2,
                label: if self.hotkey_active.is_empty() {
                    "Convert clipboard now".into()
                } else {
                    format!("Convert clipboard now ({})", hotkey_label(&self.hotkey_active))
                },
                checked: false,
                separator_before: false,
            },
        ];
        if self.watch.active() {
            items.push(MenuItem { id: 3, label: "Pause watching".into(), checked: self.watch.paused(), separator_before: false });
        }
        items.push(MenuItem { id: 4, label: "Archive compression…".into(), checked: false, separator_before: false });
        if let Ok(mut b) = TRAY_BASE.lock() {
            *b = (lines, items);
        }
        compose_tray(t, &self.archive.snapshot());
    }

    fn keep_running_in_tray(&mut self) -> bool {
        let archive_busy = self.archive.busy();
        let archive_auto = self.s.archive.auto && !self.s.archive.folders.is_empty();
        if !(self.watch.active() || !self.hotkey_active.is_empty() || archive_busy || archive_auto) {
            return false;
        }
        if !self.told_tray {
            self.told_tray = true;
            let why = if archive_busy {
                "compressing your archive".to_string()
            } else if self.watch.active() {
                "watching your folder".to_string()
            } else if !self.hotkey_active.is_empty() {
                format!("ready: copy a picture and press {}", hotkey_label(&self.hotkey_active))
            } else {
                "ready to compress your archive when the PC is idle".to_string()
            };
            self.notify("File Converter", &format!("Still running in the tray, {why}. Right-click the tray icon to quit."), false);
        }
        true
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        self.watch.stop();
        if let Some(t) = &self.tray {
            t.clear_hotkey();
            t.remove_icon();
        }
        if self.runner.busy() {
            self.runner.cancel();
        }
        if self.archive.busy() {
            self.archive.stop();
            std::thread::sleep(Duration::from_millis(600)); // let it remove its unfinished file
        }
        let _ = self.read_settings().save();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    /// The clipboard hotkey: convert whatever was copied, put the result back on the clipboard.
    fn convert_clipboard(&self) {
        if self.hotkey_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let busy = self.hotkey_busy.clone();
        let tray = self.tray;
        let key = self.hotkey_active.clone();
        std::thread::spawn(move || {
            let notify = |t: &str, m: &str| {
                if let Some(tr) = &tray {
                    tr.notify(t, m);
                }
            };
            let run = || -> Option<()> {
                let Some(payload) = clip::read() else {
                    let k = if key.is_empty() { "the hotkey".to_string() } else { hotkey_label(&key) };
                    notify("Nothing to convert", &format!("Copy a picture or some files first, then press {k}."));
                    return None;
                };
                let files = match payload {
                    Payload::Image(img) => vec![clip::save_image(&img).ok()?],
                    Payload::Files(f) => f,
                };
                let mut jobs = make_jobs(&files);
                if jobs.is_empty() {
                    notify("Nothing to convert", "The clipboard doesn't hold pictures, videos, audio or PDFs.");
                    return None;
                }
                let mut s = Settings::load();
                let fmt = s.general.hotkey_format.clone();
                if let Some(p) = fmt.strip_prefix("preset:").filter(|p| s.presets.contains_key(*p)) {
                    s = s.with_preset(p);
                } else {
                    s.image.fmt = fmt;
                }
                s.out_dir.clear(); // next to the original (pasted pictures live in Pictures\File Converter)
                s.general.recycle_originals = false;
                s.image.combine_pdf = false;
                s.video.join = false;
                s.audio.join = false;
                if jobs.iter().any(|j| j.kind.is_media()) && media::find_ffmpeg().is_none() {
                    jobs.retain(|j| !j.kind.is_media());
                    if jobs.is_empty() {
                        notify("FFmpeg needed", "Open File Converter and convert a video once to download FFmpeg.");
                        return None;
                    }
                }
                let (mut outs, mut failed, mut skipped) = (vec![], vec![], vec![]);
                for e in Runner::default().start(jobs, s, || {}) {
                    match e {
                        Event::Finished { status: Status::Done, out: Some(o), .. } => outs.push(o),
                        Event::Finished { status: Status::Failed, note, .. } => failed.push(note),
                        Event::Finished { status: Status::Skipped, note, .. } => skipped.push(note),
                        Event::AllDone => break,
                        _ => {}
                    }
                }
                if !outs.is_empty() {
                    let what = clip::copy_files(&outs);
                    notify("Ready to paste", &format!("Converted {what}. Press Ctrl+V to paste it."));
                } else if let Some(f) = failed.first() {
                    notify("Couldn't convert", &f.chars().take(200).collect::<String>());
                } else {
                    notify("Nothing changed", skipped.first().map(String::as_str).unwrap_or("Nothing was converted."));
                }
                Some(())
            };
            let _ = run();
            busy.store(false, Ordering::SeqCst);
        });
    }

    fn handle_inbox(&mut self, ctx: &egui::Context) {
        for m in self.inbox.take() {
            match m {
                Msg::Files(f) => {
                    let (links, f): (Vec<String>, Vec<String>) = f.into_iter().partition(|a| crate::toast::parse_link(a).is_some());
                    for l in links {
                        match crate::toast::parse_link(&l) {
                            // this run's report, or (after a restart) the latest one
                            Some(crate::toast::Link::Report) => match self.archive.snapshot().report.or_else(|| crate::archive::history().into_iter().find_map(|r| r.report)) {
                                Some(r) => crate::winutil::open_path(&r),
                                None => {
                                    self.show_window(ctx);
                                    self.open_archive(ctx);
                                }
                            },
                            Some(crate::toast::Link::History) => {
                                self.show_window(ctx);
                                self.open_archive(ctx);
                                if let Dialog::Archive(d) = &mut self.dialog {
                                    d.open_history();
                                }
                            }
                            None => {}
                        }
                    }
                    if f.is_empty() {
                        continue;
                    }
                    self.show_window(ctx);
                    let paths: Vec<PathBuf> = f.into_iter().map(PathBuf::from).collect();
                    if !paths.is_empty() {
                        self.add_paths(&paths);
                    }
                }
                Msg::Tray(TrayEvent::Open) | Msg::Tray(TrayEvent::Menu(1)) => self.show_window(ctx),
                Msg::Tray(TrayEvent::Hotkey) | Msg::Tray(TrayEvent::Menu(2)) => self.convert_clipboard(),
                Msg::Tray(TrayEvent::Menu(3)) => {
                    self.watch.set_paused(!self.watch.paused());
                    self.update_tray();
                }
                Msg::Tray(TrayEvent::Menu(4)) => {
                    self.show_window(ctx);
                    self.open_archive(ctx);
                }
                Msg::Tray(TrayEvent::Menu(5)) => {
                    let st = self.archive.snapshot();
                    if st.phase == crate::archive::Phase::Paused {
                        self.archive.resume();
                    } else {
                        self.archive.pause(false);
                    }
                    if let Some(t) = self.tray {
                        compose_tray(t, &self.archive.snapshot());
                    }
                }
                Msg::Tray(TrayEvent::Menu(9)) => self.quit(ctx),
                Msg::Tray(TrayEvent::Menu(_)) => {}
                Msg::Update(info) => {
                    if !self.visible {
                        self.notify("Update available", &format!("File Converter {} is ready. Open the app to update.", info.version), false);
                    }
                    self.update = Some(info);
                }
            }
        }
    }

    fn auto_check_update(&mut self, ctx: &egui::Context) {
        if self.update_checked || self.launched.elapsed() < Duration::from_secs(4) {
            if !self.update_checked {
                ctx.request_repaint_after(Duration::from_secs(4));
            }
            return;
        }
        self.update_checked = true;
        let mut s = Settings::load();
        if !(updater::configured() && s.general.check_updates) {
            return;
        }
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        if s.general.last_update_check == today {
            return;
        }
        s.general.last_update_check = today.clone();
        let _ = s.save();
        self.s.general.last_update_check = today;
        let (inbox, ctx) = (self.inbox.clone(), ctx.clone());
        std::thread::spawn(move || {
            if let Ok(Some(info)) = updater::check() {
                inbox.push(Msg::Update(info));
                ctx.request_repaint();
            }
        });
    }

    fn open_archive(&mut self, ctx: &egui::Context) {
        if !matches!(self.dialog, Dialog::Archive(_)) {
            let _ = self.read_settings().save();
            self.dialog = Dialog::Archive(ArchiveDialog::new(ctx, Settings::load().archive));
        }
    }

    fn start_update(&mut self, ctx: &egui::Context, info: updater::UpdateInfo) {
        if self.runner.busy() {
            self.hwnd.info("Wait for the current conversion to finish first.");
            return;
        }
        self.dialog = Dialog::Update(Download::update(ctx, info));
    }

    // ================================================================= settings <-> form
    fn read_settings(&mut self) -> Settings {
        let f = &self.form;
        let s = &mut self.s;
        s.image.max_width = num(&f.i_w);
        s.image.max_height = num(&f.i_h);
        s.image.target_kb = if f.target_on { Some(num(&f.target)).filter(|v| *v > 0).unwrap_or(500) } else { 0 };
        s.video.compress_mb = if f.comp_on { Some(num(&f.comp)).filter(|v| *v > 0).unwrap_or(10) } else { 0 };
        s.general.name_pattern = if f.pattern.trim().is_empty() { "{name}".into() } else { f.pattern.trim().to_string() };
        s.general.subfolder = f.sub.trim().to_string();
        s.out_dir = if f.out_custom { f.out_dir.trim().to_string() } else { String::new() };
        s.clone()
    }

    fn load_form(&mut self, kinds: &[Kind]) {
        let s = &self.s;
        if kinds.contains(&Kind::Image) {
            self.form.i_w = if s.image.max_width > 0 { s.image.max_width.to_string() } else { String::new() };
            self.form.i_h = if s.image.max_height > 0 { s.image.max_height.to_string() } else { String::new() };
            self.form.target_on = s.image.target_kb > 0;
            if s.image.target_kb > 0 {
                self.form.target = s.image.target_kb.to_string();
            }
        }
        if kinds.contains(&Kind::Video) {
            self.form.comp_on = s.video.compress_mb > 0;
            if s.video.compress_mb > 0 {
                self.form.comp = s.video.compress_mb.to_string();
            }
        }
    }

    // ================================================================= presets
    fn apply_preset(&mut self) {
        let name = self.preset_sel.clone();
        if name.is_empty() {
            return;
        }
        let kinds = self.s.preset_kinds(&name);
        let base = self.read_settings();
        let applied = base.with_preset(&name);
        self.s.image = applied.image;
        self.s.video = applied.video;
        self.s.audio = applied.audio;
        self.s.pdf = applied.pdf;
        self.load_form(&kinds);
        if let Some(k) = kinds.first() {
            self.panel = *k;
        }
        self.status = format!("Applied preset “{name}”.");
    }

    fn delete_preset(&mut self) {
        let name = self.preset_sel.clone();
        if name.is_empty() || !self.hwnd.ask(&format!("Delete the preset “{name}”?")) {
            return;
        }
        self.s.presets.shift_remove(&name);
        let _ = self.read_settings().save();
        shell::sync(&self.s.presets);
        self.preset_sel.clear();
    }

    // ================================================================= adding files
    pub fn add_paths(&mut self, paths: &[PathBuf]) {
        let jobs = make_jobs(paths);
        let n_jobs = jobs.len();
        let added = self.list.add(jobs);
        let files = paths.iter().filter(|p| p.is_file()).count();
        let ignored = files.saturating_sub(n_jobs);
        if added > 0 && !self.runner.busy() {
            let mut t = format!("{added} file{} added. Choose a format, then press Convert.", plural(added));
            if ignored > 0 {
                t.push_str(&format!("  ({ignored} unsupported file{} ignored)", plural(ignored)));
            }
            self.status = t;
        } else if ignored > 0 && added == 0 {
            self.status = "Those files aren't images, videos, audio or PDFs.".into();
        }
        if added > 0 {
            self.switch_panel_if_empty();
        }
    }

    fn switch_panel_if_empty(&mut self) {
        let has = |k: Kind| self.list.jobs.iter().any(|j| j.kind == k);
        if !self.runner.busy() && !self.list.jobs.is_empty() && !has(self.panel) {
            if let Some(k) = Kind::ALL.into_iter().find(|k| has(*k)) {
                self.panel = k;
            }
        }
    }

    fn add_payload(&mut self, payload: Payload) {
        self.clip_seen.insert(clip::signature(&payload));
        self.clip_offer = None;
        match payload {
            Payload::Files(f) => self.add_paths(&f),
            Payload::Image(img) => match clip::save_image(&img) {
                Ok(path) => {
                    self.add_paths(std::slice::from_ref(&path));
                    self.status = format!(
                        "Added the picture as {} (saved in Pictures\\File Converter). Pick a format, then press Convert.",
                        file_name(&path)
                    );
                    if let Some(j) = self.list.jobs.iter().find(|j| j.src == path) {
                        let id = j.id;
                        self.list.select_only(id);
                    }
                }
                Err(e) => self.status = format!("Couldn't save the pasted picture: {e}"),
            },
        }
    }

    fn paste(&mut self) {
        match clip::read() {
            Some(p) => self.add_payload(p),
            None => self.status = "Nothing to paste. Copy files in Explorer, copy a picture, or take a screenshot (Win+Shift+S) first.".into(),
        }
    }

    /// Offer to add whatever usable thing is on the clipboard (once per new copy).
    fn check_clipboard(&mut self) {
        let seq = clip::sequence();
        if seq == self.clip_seq {
            return;
        }
        self.clip_seq = seq;
        if clip::is_ours() {
            return;
        }
        let Some(payload) = clip::read() else {
            self.clip_offer = None;
            return;
        };
        let sig = clip::signature(&payload);
        if let Payload::Files(f) = &payload {
            let known: HashSet<&PathBuf> = self.list.jobs.iter().map(|j| &j.src).collect();
            if f.iter().all(|p| known.contains(p)) {
                self.clip_seen.insert(sig.clone());
            }
        }
        if self.clip_seen.contains(&sig) {
            return;
        }
        self.clip_offer = Some((clip::describe(&payload), sig));
    }

    fn pick_files(&mut self) {
        let f = self.hwnd.files("Add files");
        self.add_paths(&f);
    }

    // ================================================================= estimate, preview, edit
    fn target_image(&self) -> Option<&Job> {
        let sel = self.list.selected_jobs().into_iter().find(|j| j.kind == Kind::Image);
        sel.or_else(|| self.list.jobs.iter().find(|j| j.kind == Kind::Image))
    }

    fn tick_estimate(&mut self, ctx: &egui::Context) {
        while let Ok((gen, text)) = self.est_rx.try_recv() {
            if gen == self.est_gen {
                self.est_text = text;
            }
        }
        if self.panel != Kind::Image {
            return;
        }
        let opts = self.read_settings().image;
        let key = self.target_image().map(|j| (j.id, opts.clone(), j.img_edit.clone()));
        if key != self.est_key {
            self.est_key = key;
            self.est_due = Some(Instant::now() + Duration::from_millis(600));
        }
        let Some(due) = self.est_due else { return };
        if Instant::now() < due {
            ctx.request_repaint_after(due - Instant::now());
            return;
        }
        self.est_due = None;
        let Some(job) = self.target_image().cloned() else {
            self.est_text = "Select an image to see its estimated size.".into();
            return;
        };
        if opts.fmt == "pdf" && opts.combine_pdf {
            self.est_text = "No estimate for combined PDFs.".into();
            return;
        }
        self.est_gen += 1;
        self.est_text = format!("Estimating {}…", file_name(&job.src));
        let (gen, tx, ctx) = (self.est_gen, self.est_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let name = file_name(&job.src);
            let text = match images::render(&job.src, &opts, Some(&job.img_edit).filter(|e| e.active())) {
                Ok(r) => {
                    let mut t = format!(
                        "{name}:  {} → {} {}  ({})",
                        human_size(job.size as f64),
                        human_size(r.data.len() as f64),
                        r.ext.to_uppercase(),
                        pct_text(r.data.len() as u64, job.size)
                    );
                    if !r.note.is_empty() {
                        t.push_str(&format!("  ·  {}", r.note));
                    }
                    t
                }
                Err(e) => format!("Can't estimate {name}: {e}"),
            };
            let _ = tx.send((gen, text));
            ctx.request_repaint();
        });
    }

    fn open_preview(&mut self, ctx: &egui::Context, id: Option<u64>) {
        let job = match id {
            Some(id) => self.list.get(id).cloned(),
            None => self.target_image().cloned(),
        };
        match job {
            Some(j) => self.preview = Some(PreviewWindow::new(ctx, j.id, j.src.clone(), j.img_edit.clone())),
            None => self.hwnd.info("Add an image first."),
        }
    }

    fn edit_image(&mut self, id: Option<u64>) {
        let job = match id {
            Some(id) => self.list.get(id).cloned(),
            None => self.target_image().cloned(),
        };
        let Some(j) = job else { return self.hwnd.info("Add a picture first.") };
        match ImageEditDialog::new(j.id, j.src.clone(), &j.img_edit) {
            Ok(d) => self.dialog = Dialog::ImageEdit(d),
            Err(e) => self.hwnd.warn(&format!("Can't open this picture for editing:\n{e}")),
        }
    }

    fn edit_media(&mut self, ctx: &egui::Context, id: Option<u64>, kind: Kind) {
        let job = match id {
            Some(id) => self.list.get(id).cloned(),
            None => {
                let sel = self.list.selected_jobs().into_iter().find(|j| j.kind == kind).cloned();
                sel.or_else(|| self.list.jobs.iter().find(|j| j.kind == kind).cloned())
            }
        };
        let Some(j) = job else {
            return self.hwnd.info(if kind == Kind::Video { "Add a video first." } else { "Add an audio file first." });
        };
        match self.ensure_ffmpeg(ctx, Pending::EditMedia(j.id)) {
            FfmpegState::Ready => {}
            _ => return,
        }
        let shared = self.s.video.tracks.as_deref().map(|t| (t, self.s.video.tracks_from));
        match TrimDialog::new(j.id, j.src.clone(), j.kind, &j.edit, shared) {
            Ok(d) => self.dialog = Dialog::Trim(d),
            Err(e) => self.hwnd.warn(&e),
        }
    }

    fn ensure_ffmpeg(&mut self, ctx: &egui::Context, then: Pending) -> FfmpegState {
        if media::find_ffmpeg().is_some() {
            return FfmpegState::Ready;
        }
        let yes = self.hwnd.ask_custom(
            "One-time download",
            "Converting audio and video needs FFmpeg, a free open-source tool.\n\nFile Converter can download it now (about 110 MB, one time only). It's saved in File Converter's own folder; no admin rights needed.",
            "Download",
            "Cancel",
        );
        if !yes {
            return FfmpegState::Declined;
        }
        self.pending = Some(then);
        self.dialog = Dialog::Ffmpeg(Download::ffmpeg(ctx));
        FfmpegState::Downloading
    }

    // ================================================================= converting
    fn convert(&mut self, ctx: &egui::Context) {
        if self.runner.busy() {
            return;
        }
        if self.list.jobs.is_empty() {
            return self.pick_files();
        }
        let mut todo: Vec<Job> = self
            .list
            .jobs
            .iter()
            .filter(|j| matches!(j.status, Status::Waiting | Status::Failed | Status::Cancelled))
            .cloned()
            .collect();
        if todo.is_empty() {
            todo = self.list.jobs.clone();
        }
        let mut s = self.read_settings();
        if !s.out_dir.is_empty() {
            let mut recent: Vec<String> = s.general.recent_dirs.iter().filter(|d| !d.eq_ignore_ascii_case(&s.out_dir)).cloned().collect();
            recent.truncate(7);
            recent.insert(0, s.out_dir.clone());
            s.general.recent_dirs = recent.clone();
            self.s.general.recent_dirs = recent;
            if let Err(e) = std::fs::create_dir_all(&s.out_dir) {
                return self.hwnd.warn(&format!("Can't use that output folder:\n{e}"));
            }
        }
        let _ = s.save();
        if s.general.recycle_originals && !self.hwnd.ask(&format!("After converting, move the original file{} to the Recycle Bin?", plural(todo.len()))) {
            return;
        }
        if todo.iter().any(|j| j.kind.is_media()) {
            match self.ensure_ffmpeg(ctx, Pending::Convert) {
                FfmpegState::Ready => {}
                FfmpegState::Downloading => return,
                FfmpegState::Declined => {
                    todo.retain(|j| !j.kind.is_media());
                    if todo.is_empty() {
                        return;
                    }
                }
            }
        }
        let ids: Vec<u64> = todo.iter().map(|j| j.id).collect();
        self.list.mark_waiting(&ids);
        let todo: Vec<Job> = self.list.jobs.iter().filter(|j| ids.contains(&j.id)).cloned().collect();
        self.running = ids;
        self.done_count = 0;
        self.media_progress.clear();
        self.started_at = Instant::now();
        self.progress = 0.0;
        self.can_open = false;
        self.status = format!("Converting {} file{}…", todo.len(), plural(todo.len()));
        self.taskbar.set(0.0);
        let c = ctx.clone();
        self.rx = Some(self.runner.start(todo, s, move || c.request_repaint()));
    }

    fn pump_runner(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.rx else { return };
        let events: Vec<Event> = rx.try_iter().collect();
        let mut all_done = false;
        for e in events {
            self.list.apply(&e);
            match &e {
                Event::Progress(id, p) => {
                    self.media_progress.insert(*id, *p);
                }
                Event::Finished { id, status, out, .. } => {
                    self.media_progress.remove(id);
                    self.done_count += 1;
                    if *status == Status::Done && out.is_some() {
                        self.can_open = true;
                    }
                }
                Event::AllDone => all_done = true,
                _ => {}
            }
        }
        let total = self.running.len().max(1) as f32;
        self.progress = ((self.done_count as f32 + self.media_progress.values().sum::<f32>()) / total).min(1.0);
        if !all_done {
            self.taskbar.set(self.progress as f64);
            return;
        }
        self.rx = None;
        self.progress = 1.0;
        let jobs: Vec<&Job> = self.list.jobs.iter().filter(|j| self.running.contains(&j.id)).collect();
        let mut text = summary(&jobs);
        if self.s.general.copy_result {
            let outs: Vec<PathBuf> = jobs.iter().filter(|j| j.status == Status::Done).filter_map(|j| j.out.clone()).collect();
            let what = clip::copy_files(&outs);
            if !what.is_empty() {
                text.push_str(&format!("  ·  copied {what} to the clipboard"));
            }
        }
        let failed = jobs.iter().any(|j| j.status == Status::Failed);
        self.status = text.clone();
        if failed {
            self.taskbar.error();
        } else {
            self.taskbar.clear();
        }
        crate::ui::flash(self.hwnd.0);
        let focused = ctx.input(|i| i.focused);
        if !focused || self.started_at.elapsed() > Duration::from_secs(15) {
            self.notify("Conversion finished", &text, false);
        }
    }

    fn open_output(&self) {
        let outs: Vec<&PathBuf> = self.list.jobs.iter().filter(|j| self.running.contains(&j.id)).filter_map(|j| j.out.as_ref()).filter(|o| o.exists()).collect();
        if let Some(o) = outs.last() {
            winutil::open_folder(o);
        }
    }

    // ================================================================= drawing
    fn header(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let p = pal(ui);
        ui.horizontal(|ui| {
            if let Some(l) = &self.logo {
                ui.add(egui::Image::new((l.id(), Vec2::splat(40.0))));
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(bold("File Converter", 23.0));
                ui.label(RichText::new("Convert and compress images, videos, audio and PDFs. Your originals are never changed.").color(p.muted));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if ghost(ui, "⚙  Settings").clicked() {
                    let s = self.read_settings();
                    self.dialog = Dialog::Settings(SettingsDialog::new(s));
                }
                if ghost(ui, "🕘  History").on_hover_text("Past conversions, with undo").clicked() {
                    self.dialog = Dialog::History(HistoryDialog::new());
                }
                let r = ghost(ui, "📦  Archive").on_hover_text("Shrink everything in folders you keep (photos, videos, recordings). Drop a folder here to scan it once.");
                self.archive_btn = Some(r.rect);
                if ctx.input(|i| !i.raw.hovered_files.is_empty()) && self.cursor_in(ctx, r.rect) {
                    ui.painter().rect_stroke(r.rect.expand(2.0), 6.0, egui::Stroke::new(2.0, pal(ui).accent), egui::StrokeKind::Outside);
                    r.clone().on_hover_text("Drop to scan this folder once");
                }
                if r.clicked() {
                    self.open_archive(ctx);
                }
            });
        });
        let st = self.archive.snapshot();
        if st.busy() && !matches!(self.dialog, Dialog::Archive(_)) {
            let text = match st.phase {
                crate::archive::Phase::Scanning => format!("Archive compression: looking through your folders ({} files so far)…", st.scan_seen),
                crate::archive::Phase::Paused => format!("Archive compression paused: {} of {} files, saved {} so far.", st.done, st.total, human_size(st.saved() as f64)),
                _ => format!(
                    "Archive compression: {} of {} files, saved {} so far{}.",
                    st.done,
                    st.total,
                    human_size(st.saved() as f64),
                    st.remaining().map(|s| format!(", about {} left", crate::archive::duration_text(s))).unwrap_or_default()
                ),
            };
            banner(ui, "📦", &text, |ui| {
                if primary_small(ui, "Open").clicked() {
                    self.open_archive(ctx);
                }
            });
            ctx.request_repaint_after(Duration::from_millis(1000));
        }
        if let Some(info) = self.update.clone() {
            banner(ui, "⬆", &format!("File Converter {} is available. Updating takes a few seconds and keeps your settings.", info.version), |ui| {
                if ghost(ui, "Later").clicked() {
                    self.update = None;
                }
                if primary_small(ui, "Update now").clicked() {
                    self.start_update(ctx, info.clone());
                }
            });
        }
    }

    fn files_card(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.horizontal(|ui| {
                if ui.button("+  Add files").on_hover_text("Ctrl+O").clicked() {
                    self.pick_files();
                }
                if ui.button("Add folder").clicked() {
                    if let Some(d) = self.hwnd.folder("Add a folder (includes subfolders)") {
                        self.add_paths(&[d]);
                    }
                }
                if ui.button("📋  Paste").on_hover_text("Add copied files, folders or pictures (Ctrl+V)").clicked() {
                    self.paste();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost(ui, "Clear list").clicked() && !self.runner.busy() {
                        self.list.clear();
                        self.progress = 0.0;
                        self.status = "Add files to get started.".into();
                        self.est_text = "Select an image to see its estimated size.".into();
                        self.clip_seen.clear();
                    }
                    let n = self.list.jobs.len();
                    if n > 0 {
                        muted(ui, &format!("{n} file{}", plural(n)));
                    }
                });
            });
            if let Some((desc, sig)) = self.clip_offer.clone() {
                let one = !desc.contains("copied files");
                banner(ui, "📋", &desc, |ui| {
                    if ghost(ui, "✕").on_hover_text("Not now").clicked() {
                        self.clip_seen.insert(sig.clone());
                        self.clip_offer = None;
                    }
                    if primary_small(ui, if one { "Add it" } else { "Add them" }).clicked() {
                        if let Some(p) = clip::read() {
                            self.add_payload(p);
                        }
                        self.clip_offer = None;
                    }
                });
            }
            let events = self.list.show(ui, true);
            for e in events {
                match e {
                    TableEvent::EditMedia(id) => {
                        let k = self.list.get(id).map(|j| j.kind).unwrap_or(Kind::Video);
                        self.edit_media(ctx, Some(id), k);
                    }
                    TableEvent::EditImage(id) => self.edit_image(Some(id)),
                    TableEvent::Preview(id) => self.open_preview(ctx, Some(id)),
                    TableEvent::OverrideChanged(id) => {
                        if let Some(j) = self.list.get(id) {
                            let to = if j.fmt.is_empty() { "the format chosen in the panel".into() } else { j.fmt.to_uppercase() };
                            self.status = format!("{} will be converted to {to}.", file_name(&j.src));
                        }
                    }
                    TableEvent::Copied(what) => self.status = format!("Copied {what}. Paste it anywhere with Ctrl+V."),
                    TableEvent::Changed => {}
                }
            }
        });
    }

    fn settings_card(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            ui.set_min_height(ui.available_height());
            let p = pal(ui);
            // presets
            ui.horizontal(|ui| {
                ui.label("Preset");
                let mut items = vec![(String::new(), "Choose a preset…".to_string())];
                for name in self.s.presets.keys() {
                    let kinds: Vec<&str> = self.s.preset_kinds(name).iter().map(|k| match k {
                        Kind::Image => "images",
                        Kind::Video => "video",
                        Kind::Audio => "audio",
                        Kind::Pdf => "PDF",
                    }).collect();
                    items.push((name.clone(), format!("{name}   ({})", kinds.join(", "))));
                }
                if combo(ui, "preset", &mut self.preset_sel, &items, 230.0) {
                    self.apply_preset();
                }
                if ui.button("Save…").on_hover_text("Save current settings as a preset").clicked() {
                    self.dialog = Dialog::SavePreset(SavePresetDialog::new(self.panel, self.s.presets.keys().cloned().collect()));
                }
                if ghost(ui, "✕").on_hover_text("Delete the selected preset").clicked() {
                    self.delete_preset();
                }
            });
            // segmented tabs
            egui::Frame::new().fill(p.surface2).corner_radius(10).inner_margin(4).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let w = (ui.available_width() - 12.0) / 4.0;
                    for (k, name) in Kind::ALL.into_iter().zip(["Images", "Video", "Audio", "PDF"]) {
                        let n = self.list.jobs.iter().filter(|j| j.kind == k).count();
                        let text = if n > 0 { format!("{name}  {n}") } else { name.to_string() };
                        let on = self.panel == k;
                        let b = egui::Button::new(bold(text, 14.0).color(if on { p.text } else { p.muted }))
                            .fill(if on { p.surface } else { Color32::TRANSPARENT })
                            .stroke(Stroke::new(1.0, if on { p.border } else { Color32::TRANSPARENT }));
                        if ui.add_sized([w, 32.0], b).clicked() {
                            self.panel = k;
                        }
                    }
                });
            });
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.set_width(ui.available_width() - 8.0);
                match self.panel {
                    Kind::Image => self.image_panel(ui, ctx),
                    Kind::Video => self.video_panel(ui, ctx),
                    Kind::Audio => self.audio_panel(ui, ctx),
                    Kind::Pdf => self.pdf_panel(ui),
                }
            });
        });
    }

    fn image_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        section(ui, "Convert to");
        chips(ui, IMAGE_OUT, &mut self.s.image.fmt, 4);
        let fmt = self.s.image.fmt.clone();
        hint(ui, &hints(IMAGE_HINTS, &fmt));
        section(ui, "Quality");
        let lossless = ["png", "gif", "bmp", "tiff", "ico"].contains(&fmt.as_str());
        ui.horizontal(|ui| {
            ui.add_enabled(!lossless, egui::Slider::new(&mut self.s.image.quality, 1..=100).show_value(false));
            let q = self.s.image.quality;
            let word = if q >= 90 { "Best" } else if q >= 75 { "High" } else if q >= 50 { "Medium" } else { "Low" };
            ui.label(if lossless { "Lossless".to_string() } else { format!("{q}  ·  {word}") });
        });
        section(ui, "Resize");
        ui.horizontal(|ui| {
            ui.label("Width");
            num_edit(ui, &mut self.form.i_w, "Any", 70.0, true);
            ui.label("Height");
            num_edit(ui, &mut self.form.i_h, "Any", 70.0, true);
            muted(ui, "px max");
        });
        hint(ui, "Leave blank to keep the original size. Never enlarges.");
        section(ui, "File size limit");
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.form.target_on, "Keep each image under");
            num_edit(ui, &mut self.form.target, "500", 74.0, self.form.target_on);
            muted(ui, "KB");
        });
        section(ui, "Options");
        ui.checkbox(&mut self.s.image.strip_metadata, "Remove metadata (GPS, camera)")
            .on_hover_text("Strips hidden EXIF data such as GPS location, camera model and date. Colours are kept.");
        if fmt == "png" || fmt == "same" {
            ui.checkbox(&mut self.s.image.png_reduce_colors, "Shrink PNGs to 256 colours")
                .on_hover_text("Often 50-80% smaller. Slight quality loss on photos; invisible on screenshots and graphics.");
        }
        if fmt == "pdf" {
            ui.checkbox(&mut self.s.image.combine_pdf, "Combine all images into one PDF");
        }
        section(ui, "Watermark");
        ui.checkbox(&mut self.s.image.wm_enabled, "Add a watermark to every image");
        if self.s.image.wm_enabled {
            ui.add(egui::TextEdit::singleline(&mut self.s.image.wm_text).hint_text("Text, e.g. © Your Name").desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                let mut logo = if self.s.image.wm_image.is_empty() { String::new() } else { file_name(std::path::Path::new(&self.s.image.wm_image)) };
                ui.add_enabled(false, egui::TextEdit::singleline(&mut logo).hint_text("…or a logo picture (optional)").desired_width(ui.available_width() - 110.0));
                if ui.button("Choose…").clicked() {
                    if let Some(f) = self.hwnd.picture("Choose a logo") {
                        self.s.image.wm_image = f.to_string_lossy().into_owned();
                    }
                }
                if ghost(ui, "✕").on_hover_text("No logo").clicked() {
                    self.s.image.wm_image.clear();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Position");
                let items: Vec<(String, String)> = [("br", "Bottom right"), ("bl", "Bottom left"), ("tr", "Top right"), ("tl", "Top left"), ("center", "Centre"), ("tile", "Repeat across")]
                    .iter()
                    .map(|(k, l)| (k.to_string(), l.to_string()))
                    .collect();
                combo(ui, "wmpos", &mut self.s.image.wm_position, &items, 160.0);
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().slider_width = 110.0;
                ui.label("Opacity");
                ui.add(egui::Slider::new(&mut self.s.image.wm_opacity, 10..=100).show_value(false));
                ui.label("Size");
                ui.add(egui::Slider::new(&mut self.s.image.wm_size, 5..=80).show_value(false));
            });
        }
        section(ui, "Edit (optional)");
        ui.horizontal(|ui| {
            if ui.button("✂  Crop / rotate / flip selected…").clicked() {
                self.edit_image(None);
            }
            muted(ui, "only if you want to");
        });
        section(ui, "Preview");
        hint(ui, &self.est_text.clone());
        if ui.button("Open preview…").on_hover_text("Compare original and converted side by side").clicked() {
            self.open_preview(ctx, None);
        }
    }

    fn video_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let fmt = self.s.video.fmt.clone();
        let container = ["mp4", "mkv", "mov", "webm", "avi", "same"].contains(&fmt.as_str());
        let compress = self.form.comp_on && container;
        let recode = container && !compress && self.s.video.vcodec != "copy";
        info_box(
            ui,
            &if compress {
                "Shrinking to a size limit re-encodes the video (as H.264), so quality drops.".to_string()
            } else if recode {
                format!(
                    "Re-encodes the video as {}. Videos that already are {} are only copied into the new format. Uses your graphics card when it can (fast), otherwise the processor (slower).",
                    crate::media::codec_label(&self.s.video.vcodec),
                    crate::media::codec_label(&self.s.video.vcodec)
                )
            } else {
                "No re-encoding. The video is copied into the new format exactly as it is, so there's no quality loss and it only takes seconds.".to_string()
            },
        );
        section(ui, "Change format");
        chips(ui, VIDEO_OUT, &mut self.s.video.fmt, 3);
        if container && !compress {
            section(ui, "Video codec");
            chips(ui, crate::media::VIDEO_CODECS, &mut self.s.video.vcodec, 4);
            hint(ui, match self.s.video.vcodec.as_str() {
                "h264" => "Plays on everything: old TVs, phones, editors, browsers, Discord. Biggest files of the three.",
                "hevc" => "About half the size of H.264 at the same quality. Plays on most devices from the last few years; Windows may need the HEVC Video Extension.",
                "av1" => "Smallest files, about a third smaller than H.265. Plays on recent phones, browsers and PCs; older devices and some editors can't open it.",
                _ => "Keeps the video stream exactly as it is.",
            });
            if recode {
                chips(ui, &[("best", "Best"), ("high", "High"), ("small", "Smaller")], &mut self.s.video.vquality, 3);
                hint(ui, match self.s.video.vquality.as_str() {
                    "best" => "Visually identical, even paused. Bigger files.",
                    "small" => "Smaller files; fine detail softens a little.",
                    _ => "Looks the same as the original in normal viewing.",
                });
            }
        }
        section(ui, "Extract the audio");
        chips(ui, VIDEO_AUDIO_OUT, &mut self.s.video.fmt, 5);
        section(ui, "Other");
        chips(ui, &[("gif", "Animated GIF")], &mut self.s.video.fmt, 2);
        hint(ui, &hints(VIDEO_HINTS, &self.s.video.fmt.clone()));
        section(ui, "Edit");
        ui.horizontal(|ui| {
            if ui.button("✂  Trim, rotate, audio tracks…").on_hover_text("For the selected video").clicked() {
                self.edit_media(ctx, None, Kind::Video);
            }
            muted(ui, "or double-click a video");
        });
        let fmt = self.s.video.fmt.clone();
        if !["audio", "wav", "flac"].contains(&fmt.as_str()) {
            section(ui, "Options");
        }
        if container {
            ui.checkbox(&mut self.s.video.remove_audio, "Remove audio track");
        }
        if let (Some(t), false) = (&self.s.video.tracks, self.s.video.remove_audio) {
            let langs: Vec<String> = t.iter().map(|k| if k.language.is_empty() { format!("track {}", k.src + 1) } else { k.language.to_uppercase() }).collect();
            let text = if t.is_empty() {
                format!("Audio tracks: none kept (videos with {} tracks)", self.s.video.tracks_from)
            } else {
                format!("Audio tracks: keeping {} of {} ({}) for videos with {} tracks", t.len(), self.s.video.tracks_from, langs.join(", "), self.s.video.tracks_from)
            };
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(text).wrap()).on_hover_text("Set with “Use for all videos” in the track editor. Videos with a different number of audio tracks keep theirs as they are.");
                if ghost(ui, "✕").on_hover_text("Stop applying this track choice").clicked() {
                    self.s.video.tracks = None;
                    self.s.video.tracks_from = 0;
                }
            });
        }
        if ["mp4", "mkv", "mov", "same"].contains(&fmt.as_str()) && !compress {
            ui.checkbox(&mut self.s.video.keep_subtitles, "Keep subtitles")
                .on_hover_text("MKV keeps all subtitles. MP4/MOV keep text subtitles; image-based ones are dropped.");
        }
        if container && !compress && !recode {
            ui.checkbox(&mut self.s.video.join, "Join all videos into one file").on_hover_text(
                "In list order (reorder with Alt+Up/Down). No re-encoding, so videos must share codec, size and audio format, e.g. clips from the same camera.",
            );
        }
        if fmt == "mp3" || fmt == "m4a" {
            ui.horizontal(|ui| {
                ui.label("Audio quality");
                let items: Vec<(i64, String)> = [128, 160, 192, 256, 320].iter().map(|b| (*b, format!("{b} kbps"))).collect();
                combo(ui, "vabr", &mut self.s.video.audio_bitrate, &items, 120.0);
            });
        }
        if fmt == "gif" {
            ui.horizontal(|ui| {
                ui.label("Frame rate");
                let fps: Vec<(i64, String)> = [8, 10, 12, 15, 20, 24, 30].iter().map(|f| (*f, format!("{f} fps"))).collect();
                combo(ui, "gfps", &mut self.s.video.gif_fps, &fps, 90.0);
                ui.label("Width");
                let ws: Vec<(i64, String)> = [(320, "320 px"), (480, "480 px"), (640, "640 px"), (800, "800 px"), (0, "Original")].iter().map(|(v, l)| (*v, l.to_string())).collect();
                combo(ui, "gw", &mut self.s.video.gif_width, &ws, 100.0);
            });
        }
        if container && !self.s.video.join {
            section(ui, "Shrink for sharing (re-encodes)");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.form.comp_on, "Make each video smaller than");
                num_edit(ui, &mut self.form.comp, "10", 64.0, self.form.comp_on);
                muted(ui, "MB");
            });
            hint(ui, "Off by default. This one re-encodes the video, so quality drops. Handy for Discord (10 MB) or email (25 MB).");
        }
    }

    fn audio_panel(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        section(ui, "Convert to");
        chips(ui, AUDIO_OUT, &mut self.s.audio.fmt, 3);
        let fmt = self.s.audio.fmt.clone();
        hint(ui, &hints(AUDIO_HINTS, &fmt));
        if fmt != "wav" && fmt != "flac" {
            section(ui, "Quality");
            let items: Vec<(i64, String)> = [96, 128, 160, 192, 256, 320].iter().map(|b| (*b, format!("{b} kbps{}", if *b == 192 { "  (recommended)" } else { "" }))).collect();
            combo(ui, "aabr", &mut self.s.audio.audio_bitrate, &items, 200.0);
        }
        section(ui, "Options");
        ui.checkbox(&mut self.s.audio.normalize, "Even out the volume (same loudness for every file)")
            .on_hover_text("Normalises to -16 LUFS, the level podcasts and streaming services use.");
        ui.checkbox(&mut self.s.audio.join, "Join all audio files into one (list order)")
            .on_hover_text("Reorder with Alt+Up/Down. Files of different formats can be joined.");
        section(ui, "Edit (optional)");
        ui.horizontal(|ui| {
            if ui.button("✂  Trim selected…").clicked() {
                self.edit_media(ctx, None, Kind::Audio);
            }
            muted(ui, "or double-click a file");
        });
    }

    fn pdf_panel(&mut self, ui: &mut Ui) {
        section(ui, "What to do");
        chips(ui, PDF_OUT, &mut self.s.pdf.fmt, 2);
        let fmt = self.s.pdf.fmt.clone();
        hint(ui, &hints(PDF_HINTS, &fmt));
        if fmt == "png" || fmt == "jpg" {
            section(ui, "Page picture sharpness");
            let items: Vec<(i64, String)> = [(72, "72 dpi (screen, small)"), (150, "150 dpi (recommended)"), (300, "300 dpi (print, large)")].iter().map(|(v, l)| (*v, l.to_string())).collect();
            combo(ui, "dpi", &mut self.s.pdf.dpi, &items, 220.0);
        }
        if fmt == "jpg" || fmt == "compress" {
            section(ui, "Quality");
            ui.horizontal(|ui| {
                ui.add(egui::Slider::new(&mut self.s.pdf.quality, 20..=95).show_value(false));
                ui.label(self.s.pdf.quality.to_string());
            });
        }
        if fmt == "compress" {
            section(ui, "Shrink pictures inside the PDF to");
            let items: Vec<(i64, String)> = [(1200, "1200 px (smallest)"), (2000, "2000 px (recommended)"), (3000, "3000 px (sharper)")].iter().map(|(v, l)| (*v, l.to_string())).collect();
            combo(ui, "maxpx", &mut self.s.pdf.max_px, &items, 220.0);
        }
        hint(ui, "Pictures can also be combined into one PDF from the Images tab.");
    }

    fn footer(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(bold("SAVE TO", 12.0).color(pal(ui).muted));
                ui.add_space(6.0);
                ui.radio_value(&mut self.form.out_custom, false, "Next to the originals");
                ui.radio_value(&mut self.form.out_custom, true, "In this folder:");
                let r = ui.add(egui::TextEdit::singleline(&mut self.form.out_dir).hint_text("Choose a folder… (recent folders in the list)").desired_width(ui.available_width() - 130.0));
                if r.changed() {
                    self.form.out_custom = true;
                }
                let recent = self.s.general.recent_dirs.clone();
                ui.add_enabled_ui(!recent.is_empty(), |ui| {
                    ui.menu_button("▾", |ui| {
                        for d in recent {
                            if ui.button(&d).clicked() {
                                self.form.out_dir = d;
                                self.form.out_custom = true;
                                ui.close();
                            }
                        }
                    });
                });
                if ui.button("Browse…").clicked() {
                    if let Some(d) = self.hwnd.folder("Save converted files to") {
                        self.form.out_dir = d.to_string_lossy().into_owned();
                        self.form.out_custom = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(bold("NAME AS", 12.0).color(pal(ui).muted));
                ui.add_space(6.0);
                ui.add(egui::TextEdit::singleline(&mut self.form.pattern).hint_text("{name}  (keep the original name)").desired_width(ui.available_width() - 460.0))
                    .on_hover_text(format!("Name the converted files. You can use: {NAME_TOKENS}\nExamples: {{name}}_web   ·   holiday-{{nn}}   ·   {{date}} {{name}}"));
                ui.label("in subfolder");
                ui.add(egui::TextEdit::singleline(&mut self.form.sub).hint_text("none").desired_width(140.0));
                let pat = if self.form.pattern.trim().is_empty() { "{name}" } else { self.form.pattern.trim() };
                let st = render_name(pat, std::path::Path::new("holiday.jpg"), 1, "jpg").unwrap_or_else(|| "holiday".into());
                let sub = self.form.sub.trim().trim_matches(['\\', '/']);
                muted(ui, &format!("e.g. {}{st}.jpg", if sub.is_empty() { String::new() } else { format!("{sub}\\") }));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.s.general.copy_result, "Copy the results to the clipboard when done (ready to paste)").on_hover_text(
                    "Paste the converted files straight into a chat, email, document or folder with Ctrl+V. A single picture also pastes as an image (e.g. into Paint or Word).",
                );
                ui.add_space(16.0);
                ui.checkbox(&mut self.s.general.recycle_originals, "Move originals to the Recycle Bin after converting")
                    .on_hover_text("Only after a successful conversion. You can restore them from the Recycle Bin.");
            });
            ui.horizontal(|ui| {
                let busy = self.runner.busy();
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width() - 380.0);
                    ui.add(egui::Label::new(&self.status).truncate());
                    let fill = if self.progress > 0.0 { pal(ui).accent } else { Color32::TRANSPARENT };
                    ui.add(egui::ProgressBar::new(self.progress).desired_height(8.0).fill(fill));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary(ui, "Convert", !busy).on_hover_text("Ctrl+Enter").clicked() {
                        self.convert(ctx);
                    }
                    if ui.add_enabled(self.can_open, egui::Button::new("Open folder")).clicked() {
                        self.open_output();
                    }
                    if busy && ghost(ui, "Cancel").clicked() {
                        self.runner.cancel();
                    }
                });
            });
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let dialog = std::mem::replace(&mut self.dialog, Dialog::None);
        self.dialog = match dialog {
            Dialog::None => Dialog::None,
            Dialog::Settings(mut d) => match d.show(ctx, self.hwnd) {
                Outcome::Open => Dialog::Settings(d),
                Outcome::Closed | Outcome::Done(SettingsResult::Cancelled) => Dialog::None,
                Outcome::Done(SettingsResult::Saved(s)) => {
                    self.s.general = s.general;
                    self.s.watch = s.watch;
                    self.settings_changed(false);
                    Dialog::None
                }
                Outcome::Done(SettingsResult::DownloadFfmpeg) => Dialog::Ffmpeg(Download::ffmpeg(ctx)),
                Outcome::Done(SettingsResult::StartUpdate(info)) => {
                    self.start_update(ctx, info);
                    std::mem::replace(&mut self.dialog, Dialog::None)
                }
            },
            Dialog::SavePreset(mut d) => match d.show(ctx, self.hwnd) {
                Outcome::Open => Dialog::SavePreset(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done((name, kinds)) => {
                    let s = self.read_settings();
                    let snap = s.snapshot_preset(&kinds);
                    self.s.presets.insert(name.clone(), snap);
                    let _ = self.read_settings().save();
                    shell::sync(&self.s.presets);
                    self.preset_sel = name.clone();
                    self.status = format!("Saved preset “{name}”. It's also in the right-click menu if that's turned on.");
                    Dialog::None
                }
            },
            Dialog::Trim(mut d) => match d.show(ctx) {
                Outcome::Open => Dialog::Trim(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done(mut edit) => {
                    let id = d.job_id;
                    if d.for_all {
                        // the track choice becomes the Video setting; this file then follows it like the rest
                        let tracks = edit.tracks.take().unwrap_or_else(|| (0..d.track_count).map(|i| media::TrackEdit { src: i, default: i == 0, ..Default::default() }).collect());
                        self.s.video.tracks = Some(tracks);
                        self.s.video.tracks_from = d.track_count;
                        let _ = self.read_settings().save();
                    }
                    if let Some(j) = self.list.get_mut(id) {
                        j.edit = edit;
                        if j.status != Status::Running {
                            j.status = Status::Waiting;
                        }
                        let extra = j.edit.describe();
                        self.status = if d.for_all {
                            format!("Audio track choice set for every video with {} audio tracks. Press Convert to save.", d.track_count)
                        } else {
                            format!("{}: {}. Press Convert to save.", file_name(&j.src), if extra.is_empty() { "no edits".into() } else { extra })
                        };
                    }
                    Dialog::None
                }
            },
            Dialog::ImageEdit(mut d) => match d.show(ctx) {
                Outcome::Open => Dialog::ImageEdit(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done(edit) => {
                    if let Some(j) = self.list.get_mut(d.job_id) {
                        j.img_edit = edit;
                        if j.status != Status::Running {
                            j.status = Status::Waiting;
                        }
                        let extra = j.img_edit.describe();
                        self.status = format!("{}: {}. Press Convert to save.", file_name(&j.src), if extra.is_empty() { "no edits".into() } else { extra });
                    }
                    Dialog::None
                }
            },
            Dialog::History(mut d) => match d.show(ctx, self.hwnd) {
                Outcome::Open => Dialog::History(d),
                _ => Dialog::None,
            },
            Dialog::Archive(mut d) => match d.show(ctx, self.hwnd, &self.archive) {
                Outcome::Open => Dialog::Archive(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done(o) => {
                    self.s.archive = o;
                    Dialog::None
                }
            },
            Dialog::Ffmpeg(mut d) => match d.show(ctx) {
                Outcome::Open => Dialog::Ffmpeg(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done(Ok(_)) => {
                    match self.pending.take() {
                        Some(Pending::Convert) => self.convert(ctx),
                        Some(Pending::EditMedia(id)) => {
                            let k = self.list.get(id).map(|j| j.kind).unwrap_or(Kind::Video);
                            self.edit_media(ctx, Some(id), k);
                        }
                        None => {}
                    }
                    std::mem::replace(&mut self.dialog, Dialog::None)
                }
                Outcome::Done(Err(e)) => {
                    self.pending = None;
                    if e != "cancelled" && self.hwnd.ask(&format!("Couldn't download FFmpeg:\n{e}\n\nTry installing it with winget instead?")) {
                        let cmd = media::install_ffmpeg_command();
                        use std::os::windows::process::CommandExt;
                        match std::process::Command::new(cmd[0]).args(&cmd[1..]).creation_flags(0x0000_0010).spawn() {
                            Ok(_) => self.status = "Installing FFmpeg with winget in a new window. When it's done, press Convert again.".into(),
                            Err(_) => self.hwnd.warn("Couldn't find winget either. Install FFmpeg from https://www.gyan.dev/ffmpeg/builds/ and add it to PATH, then try again."),
                        }
                    }
                    Dialog::None
                }
            },
            Dialog::Update(mut d) => match d.show(ctx) {
                Outcome::Open => Dialog::Update(d),
                Outcome::Closed => Dialog::None,
                Outcome::Done(Ok(Some(path))) => {
                    let _ = self.read_settings().save();
                    updater::install(&path);
                    self.quit(ctx);
                    Dialog::None
                }
                Outcome::Done(Ok(None)) => Dialog::None,
                Outcome::Done(Err(e)) => {
                    if e != "cancelled" {
                        self.hwnd.warn(&e);
                    }
                    Dialog::None
                }
            },
        };
        if let Some(pv) = &mut self.preview {
            if !pv.show(ctx, &mut self.s.image) {
                self.preview = None;
            }
        }
    }

    /// Is the mouse inside this rectangle? (Asked from Windows: egui gets no pointer position during a drag from Explorer.)
    fn cursor_in(&self, ctx: &egui::Context, rect: egui::Rect) -> bool {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::Graphics::Gdi::ScreenToClient;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() || !ScreenToClient(HWND(self.hwnd.0 as *mut _), &mut pt).as_bool() {
                return false;
            }
        }
        let ppp = ctx.pixels_per_point();
        rect.contains(egui::pos2(pt.x as f32 / ppp, pt.y as f32 / ppp))
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        let folder = dropped.iter().find(|p| p.is_dir()).cloned();
        match &mut self.dialog {
            // a folder dropped on the Archive window: scan it once
            Dialog::Archive(d) => {
                if folder.is_some() {
                    d.pending_scan = folder;
                }
                return;
            }
            Dialog::None => {}
            _ => return,
        }
        if !dropped.is_empty() {
            match folder.filter(|_| self.archive_btn.is_some_and(|r| self.cursor_in(ctx, r.expand(4.0)))) {
                Some(f) => {
                    self.open_archive(ctx);
                    if let Dialog::Archive(d) = &mut self.dialog {
                        d.pending_scan = Some(f);
                    }
                }
                None => self.add_paths(&dropped),
            }
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let (open, go, pasted) = ctx.input_mut(|i| {
            let pasted = i.events.iter().any(|e| matches!(e, egui::Event::Paste(_) | egui::Event::PasteImage(_)));
            (i.consume_key(Modifiers::COMMAND, Key::O), i.consume_key(Modifiers::COMMAND, Key::Enter), pasted)
        });
        // Ctrl+V with copied files (no text or picture) produces no egui event, so also watch the keys
        let v_down = unsafe {
            use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_V};
            GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000 != 0 && GetAsyncKeyState(VK_V.0 as i32) as u16 & 0x8000 != 0
        };
        let focused = ctx.input(|i| i.focused);
        let edge = v_down && !self.ctrl_v_down && focused;
        self.ctrl_v_down = v_down;
        if open {
            self.pick_files();
        }
        if go {
            self.convert(ctx);
        }
        if pasted || edge {
            self.paste();
        }
    }
}

enum FfmpegState {
    Ready,
    Declined,
    Downloading,
}

fn banner(ui: &mut Ui, icon: &str, text: &str, right: impl FnOnce(&mut Ui)) {
    let p = pal(ui);
    egui::Frame::new().fill(p.accent_soft).stroke(Stroke::new(1.0, p.accent)).corner_radius(10).inner_margin(Margin { left: 12, right: 6, top: 4, bottom: 4 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(icon);
            ui.label(text);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right);
        });
    });
}

impl eframe::App for MainApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_inbox(ctx);
        self.pump_runner(ctx);
        self.auto_check_update(ctx);
        if self.runner.busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // closing: confirm while busy, then stay in the tray when watching / hotkey is set
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            if self.runner.busy() && !self.hwnd.ask("A conversion is running. Stop it and quit?") {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            } else {
                self.runner.cancel();
                let _ = self.read_settings().save();
                self.preview = None;
                if self.keep_running_in_tray() {
                    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    self.visible = false;
                } else {
                    self.quit(&ctx);
                }
            }
        }
        if ctx.input(|i| i.focused) {
            self.check_clipboard();
            ctx.request_repaint_after(Duration::from_millis(1000)); // keep noticing new clipboard contents
        }
        self.shortcuts(&ctx);
        self.tick_estimate(&ctx);

        let p = pal(ui);
        let side = Margin { left: 20, right: 20, top: 0, bottom: 0 };
        egui::Panel::top("header").frame(egui::Frame::new().fill(p.bg).inner_margin(Margin { top: 16, bottom: 8, ..side })).show_separator_line(false).show(ui, |ui| {
            self.header(ui, &ctx);
        });
        egui::Panel::bottom("footer").frame(egui::Frame::new().fill(p.bg).inner_margin(Margin { top: 6, bottom: 18, ..side })).show_separator_line(false).show(ui, |ui| {
            self.footer(ui, &ctx);
        });
        egui::Panel::right("panel").exact_size(470.0).resizable(false).frame(egui::Frame::new().fill(p.bg).inner_margin(Margin { left: 7, right: 20, top: 6, bottom: 6 })).show_separator_line(false).show(ui, |ui| {
            self.settings_card(ui, &ctx);
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(Margin { left: 20, right: 7, top: 6, bottom: 6 })).show(ui, |ui| {
            self.files_card(ui, &ctx);
        });
        self.dialogs(&ctx);
    }
}

/// The tray's own lines and menu items (set by update_tray); the archive part is added on top.
static TRAY_BASE: std::sync::Mutex<(Vec<String>, Vec<MenuItem>)> = std::sync::Mutex::new((Vec::new(), Vec::new()));

/// One line about archive compression for the tray tooltip, while it's working.
pub fn archive_tray_line(st: &crate::archive::State) -> Option<String> {
    use crate::archive::Phase;
    let pct = |st: &crate::archive::State| {
        let f = if st.est_total > 0.0 { st.est_done / st.est_total } else if st.total > 0 { st.done as f64 / st.total as f64 } else { 0.0 };
        (f * 100.0).clamp(0.0, 99.0) as u32
    };
    match st.phase {
        Phase::Scanning => Some("Archive: looking through folders…".into()),
        Phase::Running => Some(format!("Archive: {}% · {} saved", pct(st), human_size(st.saved() as f64))),
        Phase::Paused => Some(format!("Archive paused: {}% · {} saved", pct(st), human_size(st.saved() as f64))),
        _ => None,
    }
}

fn compose_tray(t: Tray, st: &crate::archive::State) {
    use crate::archive::Phase;
    let (mut lines, mut items) = TRAY_BASE.lock().map(|b| b.clone()).unwrap_or_default();
    if lines.is_empty() {
        lines.push("File Converter".into());
    }
    if let Some(l) = archive_tray_line(st) {
        lines.insert(1, l);
    }
    // Windows cuts tooltips at 127 characters
    let mut tip = lines.join("\n");
    if tip.chars().count() > 127 {
        tip = tip.chars().take(126).collect::<String>() + "…";
    }
    t.set_tooltip(&tip);
    if matches!(st.phase, Phase::Running | Phase::Paused) {
        let label = if st.phase == Phase::Paused { "Resume archive compression" } else { "Pause archive compression" };
        items.push(MenuItem { id: 5, label: label.into(), checked: false, separator_before: false });
    }
    items.push(MenuItem { id: 9, label: "Quit".into(), checked: false, separator_before: true });
    t.set_menu(items);
}
