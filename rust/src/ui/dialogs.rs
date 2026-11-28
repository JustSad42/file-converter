//! Dialogs: settings, save preset, image preview, picture edit, video/audio trim, history, downloads.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Align2, Color32, CursorIcon, Id, Modal, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use crate::formats::{file_name, fmt_time, human_size, parse_time, pct_text, plural, Kind};
use crate::history;
use crate::images::{self, ImageEdit};
use crate::media::{self, Edit};
use crate::settings::{config_dir, ImageOptions, Settings};
use crate::tray::HOTKEY_CHOICES;
use crate::ui::{bold, card, combo, ghost, hint, muted, pal, primary_small, section, texture, Hwnd};
use crate::{shell, updater, winutil};

pub enum Outcome<T> {
    Open,
    Closed,
    Done(T),
}

fn title(ui: &mut Ui, t: &str) {
    ui.label(bold(t, 19.0));
    ui.add_space(4.0);
}

/// Shrink a picture so the GPU can hold it as one texture.
fn fit_texture(ctx: &egui::Context, img: image::RgbaImage) -> image::RgbaImage {
    let max = ctx.input(|i| i.max_texture_side).clamp(2048, 16384) as u32;
    if img.width() <= max && img.height() <= max {
        return img;
    }
    let f = max as f64 / img.width().max(img.height()) as f64;
    image::imageops::resize(&img, (img.width() as f64 * f) as u32, (img.height() as f64 * f) as u32, image::imageops::FilterType::Triangle)
}

// ======================================================================= downloads (FFmpeg, updates)

#[derive(Default)]
struct DlState {
    done: u64,
    total: u64,
    result: Option<Result<Option<PathBuf>, String>>,
}

pub struct Download {
    title: String,
    state: Arc<Mutex<DlState>>,
    cancel: Arc<AtomicBool>,
}

impl Download {
    pub fn ffmpeg(ctx: &egui::Context) -> Self {
        let d = Self { title: "Downloading FFmpeg…".into(), state: Default::default(), cancel: Default::default() };
        let (st, cancel, ctx) = (d.state.clone(), d.cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let st2 = st.clone();
            let ctx2 = ctx.clone();
            let prog = move |done: u64, total: u64| {
                if let Ok(mut s) = st2.lock() {
                    s.done = done;
                    s.total = total;
                }
                ctx2.request_repaint_after(Duration::from_millis(100));
            };
            let r = match media::download_ffmpeg(&prog, &cancel) {
                Ok(()) => Ok(None),
                Err(media::MediaError::Cancelled) => Err("cancelled".to_string()),
                Err(media::MediaError::Failed(e)) => Err(e),
            };
            if let Ok(mut s) = st.lock() {
                s.result = Some(r);
            }
            ctx.request_repaint();
        });
        d
    }

    pub fn update(ctx: &egui::Context, info: updater::UpdateInfo) -> Self {
        let d = Self { title: "Downloading the update…".into(), state: Default::default(), cancel: Default::default() };
        let (st, cancel, ctx) = (d.state.clone(), d.cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let st2 = st.clone();
            let ctx2 = ctx.clone();
            let prog = move |done: u64, total: u64| {
                if let Ok(mut s) = st2.lock() {
                    s.done = done;
                    s.total = total;
                }
                ctx2.request_repaint_after(Duration::from_millis(100));
            };
            let r = updater::download(&info, &prog, &cancel).map(Some);
            if let Ok(mut s) = st.lock() {
                s.result = Some(r);
            }
            ctx.request_repaint();
        });
        d
    }

    /// Ok(path) when finished; Err("cancelled") or an error message.
    pub fn show(&mut self, ctx: &egui::Context) -> Outcome<Result<Option<PathBuf>, String>> {
        if let Some(r) = self.state.lock().ok().and_then(|mut s| s.result.take()) {
            return Outcome::Done(r);
        }
        let (done, total) = self.state.lock().map(|s| (s.done, s.total)).unwrap_or((0, 0));
        let mb = |b: u64| b as f64 / 1_048_576.0;
        let text = if total > 0 && done >= total {
            "Checking and unpacking…".to_string()
        } else if total > 0 {
            format!("{}  {:.0} of {:.0} MB", self.title, mb(done), mb(total))
        } else if done > 0 {
            format!("{}  {:.0} MB", self.title, mb(done))
        } else {
            self.title.clone()
        };
        Modal::new(Id::unique("download")).show(ctx, |ui| {
            ui.set_width(440.0);
            title(ui, "File Converter");
            ui.label(text);
            let f = if total > 0 { done as f32 / total as f32 } else { 0.0 };
            ui.add(egui::ProgressBar::new(f).desired_height(8.0).fill(pal(ui).accent).animate(total == 0));
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                });
            });
        });
        ctx.request_repaint_after(Duration::from_millis(200));
        Outcome::Open
    }
}

// ======================================================================= settings

pub struct SettingsDialog {
    s: Settings,
    startup: bool,
    menu_on: bool,
    error: String,
    update_text: String,
    update_rx: Option<Receiver<Result<Option<updater::UpdateInfo>, String>>>,
    pub found_update: Option<updater::UpdateInfo>,
}

pub enum SettingsResult {
    Saved(Settings),
    Cancelled,
    DownloadFfmpeg,
    StartUpdate(updater::UpdateInfo),
}

impl SettingsDialog {
    pub fn new(s: Settings) -> Self {
        Self {
            s,
            startup: winutil::startup_enabled(),
            menu_on: shell::is_installed(),
            error: String::new(),
            update_text: if updater::configured() {
                format!("You have version {}.", updater::VERSION)
            } else {
                format!("You have version {}. Updates aren't set up for this copy.", updater::VERSION)
            },
            update_rx: None,
            found_update: None,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, hwnd: Hwnd) -> Outcome<SettingsResult> {
        let mut out = Outcome::Open;
        if let Some(rx) = &self.update_rx {
            if let Ok(r) = rx.try_recv() {
                self.update_rx = None;
                match r {
                    Err(e) => self.update_text = e,
                    Ok(None) => self.update_text = format!("You have the latest version ({}).", updater::VERSION),
                    Ok(Some(info)) => {
                        self.update_text = format!("Version {} is available.", info.version);
                        if hwnd.ask(&format!("Version {} is available. Update now?\n\n{}", info.version, info.notes)) {
                            out = Outcome::Done(SettingsResult::StartUpdate(info));
                        }
                    }
                }
            }
        }
        Modal::new(Id::unique("settings")).show(ctx, |ui| {
            ui.set_width(980.0);
            title(ui, "Settings");
            ui.columns(2, |cols| {
                let (left, right) = cols.split_at_mut(1);
                self.left(&mut left[0], hwnd);
                if let Some(r) = self.right(&mut right[0], hwnd) {
                    out = Outcome::Done(r);
                }
            });
            if !self.error.is_empty() {
                ui.colored_label(pal(ui).danger, &self.error);
            }
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_small(ui, "   Done   ").clicked() {
                        if let Some(s) = self.accept() {
                            out = Outcome::Done(SettingsResult::Saved(s));
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        out = Outcome::Done(SettingsResult::Cancelled);
                    }
                });
            });
        });
        if self.update_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        out
    }

    fn left(&mut self, ui: &mut Ui, hwnd: Hwnd) {
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            section(ui, "Explorer right-click menu");
            ui.horizontal(|ui| {
                ui.label(if self.menu_on {
                    "On. Right-click files → Show more options → File Converter."
                } else {
                    "Off. Turn it on to convert straight from File Explorer."
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(if self.menu_on { "Remove" } else { "Add to right-click menu" }).clicked() {
                        if self.menu_on {
                            shell::uninstall(true);
                        } else if let Err(e) = shell::install(&self.s.presets) {
                            hwnd.warn(&format!("Couldn't update the right-click menu:\n{e}"));
                        }
                        self.menu_on = shell::is_installed();
                    }
                });
            });
            section(ui, "After converting");
            ui.checkbox(&mut self.s.general.keep_dates, "Keep the original file dates (photos stay in date order)");
            ui.checkbox(&mut self.s.general.notify, "Show a Windows notification when a batch finishes");
        });
        ui.add_space(8.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            section(ui, "Clipboard hotkey");
            hint(ui, "Copy a picture (or files) in any app, press the hotkey, then paste: you get the converted file. No need to open File Converter.");
            ui.horizontal(|ui| {
                ui.label("Hotkey");
                let items: Vec<(String, String)> = HOTKEY_CHOICES.iter().map(|(k, l)| (k.to_string(), l.to_string())).collect();
                combo(ui, "hk", &mut self.s.general.hotkey, &items, 165.0);
                ui.label("  Convert to");
                let mut fmts: Vec<(String, String)> = [("jpg", "JPG"), ("png", "PNG"), ("webp", "WebP"), ("avif", "AVIF"), ("same", "Compress (same format)")]
                    .iter()
                    .map(|(k, l)| (k.to_string(), l.to_string()))
                    .collect();
                for name in self.s.presets.keys() {
                    if self.s.preset_kinds(name).contains(&Kind::Image) {
                        fmts.push((format!("preset:{name}"), format!("Preset: {name}")));
                    }
                }
                combo(ui, "hkfmt", &mut self.s.general.hotkey_format, &fmts, 140.0);
            });
            hint(ui, "While a hotkey is set, File Converter stays in the tray after you close its window.");
            section(ui, "Startup");
            ui.checkbox(&mut self.startup, "Start File Converter with Windows (in the tray)")
                .on_hover_text("Keeps the clipboard hotkey and watch folder working without opening the app.");
        });
    }

    fn right(&mut self, ui: &mut Ui, hwnd: Hwnd) -> Option<SettingsResult> {
        let mut out = None;
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            section(ui, "Watch folder");
            hint(ui, "New files that appear in this folder are converted automatically and saved to a “Converted” subfolder.");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.s.watch.enabled, "Watch:");
                ui.add(egui::TextEdit::singleline(&mut self.s.watch.folder).hint_text("e.g. Downloads or Screenshots").desired_width(ui.available_width() - 90.0));
                if ui.button("Browse…").clicked() {
                    if let Some(d) = hwnd.folder("Folder to watch") {
                        self.s.watch.folder = d.to_string_lossy().into_owned();
                        self.s.watch.enabled = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Convert using");
                let mut items = vec![(String::new(), "Current settings in the app".to_string())];
                items.extend(self.s.presets.keys().map(|n| (n.clone(), format!("Preset: {n}"))));
                combo(ui, "wpreset", &mut self.s.watch.preset, &items, 260.0);
            });
        });
        ui.add_space(8.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            section(ui, "Updates");
            ui.add_enabled(updater::configured(), egui::Checkbox::new(&mut self.s.general.check_updates, "Check for updates automatically (once a day)"));
            ui.horizontal(|ui| {
                muted(ui, &self.update_text);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(updater::configured() && self.update_rx.is_none(), egui::Button::new("Check now")).clicked() {
                        self.update_text = "Checking…".into();
                        let (tx, rx) = channel();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(updater::check());
                            ctx.request_repaint();
                        });
                        self.update_rx = Some(rx);
                    }
                });
            });
        });
        ui.add_space(8.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            section(ui, "FFmpeg (audio and video)");
            let ff = media::find_ffmpeg();
            ui.horizontal(|ui| {
                match &ff {
                    Some((p, _)) => {
                        let own = p.to_string_lossy().to_lowercase().contains(&media::app_ffmpeg_dir().to_string_lossy().to_lowercase());
                        ui.label(format!("Installed ✓{}", if own { " (downloaded by File Converter)" } else { " (found on this PC)" }))
                            .on_hover_text(p.display().to_string());
                    }
                    None => {
                        ui.add(egui::Label::new("Not installed yet. It downloads automatically (about 110 MB) the first time you convert audio or video.").wrap());
                    }
                }
                if ff.is_none() && ui.button("Download FFmpeg").clicked() {
                    out = Some(SettingsResult::DownloadFfmpeg);
                }
            });
            section(ui, "About");
            ui.horizontal(|ui| {
                muted(ui, &format!("File Converter {}", updater::VERSION));
                if ui.button("Open settings folder").clicked() {
                    let _ = std::fs::create_dir_all(config_dir());
                    winutil::open_path(&config_dir());
                }
            });
        });
        out
    }

    fn accept(&mut self) -> Option<Settings> {
        let folder = self.s.watch.folder.trim().to_string();
        if self.s.watch.enabled && !Path::new(&folder).is_dir() {
            self.error = "Choose an existing folder to watch.".into();
            return None;
        }
        self.s.watch.folder = folder;
        self.s.watch.start_with_windows = self.startup;
        let _ = winutil::set_startup(if self.startup { Some(winutil::command_line("--background")) } else { None }.as_deref());
        let _ = self.s.save();
        Some(self.s.clone())
    }
}

// ======================================================================= save preset

pub struct SavePresetDialog {
    name: String,
    kinds: [bool; 4],
    existing: Vec<String>,
    error: String,
}

impl SavePresetDialog {
    pub fn new(current: Kind, existing: Vec<String>) -> Self {
        let kinds = Kind::ALL.map(|k| k == current);
        Self { name: String::new(), kinds, existing, error: String::new() }
    }

    pub fn show(&mut self, ctx: &egui::Context, hwnd: Hwnd) -> Outcome<(String, Vec<Kind>)> {
        let mut out = Outcome::Open;
        Modal::new(Id::unique("save-preset")).show(ctx, |ui| {
            ui.set_width(420.0);
            title(ui, "Save current settings as a preset");
            let r = ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("e.g. Instagram photos").desired_width(f32::INFINITY));
            if self.name.is_empty() && !r.has_focus() {
                r.request_focus();
            }
            muted(ui, "Use this preset for:");
            ui.horizontal(|ui| {
                for (i, l) in ["Images", "Video", "Audio", "PDF"].iter().enumerate() {
                    ui.checkbox(&mut self.kinds[i], *l);
                }
            });
            hint(ui, "Presets appear in the app and in the Explorer right-click menu.");
            if !self.error.is_empty() {
                ui.colored_label(pal(ui).danger, &self.error);
            }
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_small(ui, "  Save  ").clicked() {
                        let n = self.name.trim().to_string();
                        let kinds: Vec<Kind> = Kind::ALL.into_iter().zip(self.kinds).filter(|(_, on)| *on).map(|(k, _)| k).collect();
                        if n.is_empty() || n.contains('"') || n.contains('\\') {
                            self.error = "Give the preset a name (without quotes or backslashes).".into();
                        } else if kinds.is_empty() {
                            self.error = "Tick at least one file type.".into();
                        } else if !self.existing.contains(&n) || hwnd.ask(&format!("Replace the preset “{n}”?")) {
                            out = Outcome::Done((n, kinds));
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        out = Outcome::Closed;
                    }
                });
            });
        });
        out
    }
}

// ======================================================================= image preview

pub struct PreviewWindow {
    pub job_id: u64,
    src: PathBuf,
    edit: ImageEdit,
    orig: Option<(egui::TextureHandle, [u32; 2], u64)>,
    conv: Option<(egui::TextureHandle, [u32; 2], usize, String)>,
    zoom: f32, // 0 = fit
    status: String,
    last_opts: Option<ImageOptions>,
    due: Option<Instant>,
    gen: u64,
    rx_orig: Receiver<Result<image::RgbaImage, String>>,
    tx_conv: std::sync::mpsc::Sender<(u64, Result<(image::RgbaImage, usize, String), String>)>,
    rx_conv: Receiver<(u64, Result<(image::RgbaImage, usize, String), String>)>,
    offsets: [Vec2; 2],
    sync_to: [Option<Vec2>; 2],
    open: bool,
}

impl PreviewWindow {
    pub fn new(ctx: &egui::Context, job_id: u64, src: PathBuf, edit: ImageEdit) -> Self {
        let (tx, rx_orig) = channel();
        let (s2, c2) = (src.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(images::load_for_display_path(&s2));
            c2.request_repaint();
        });
        let (tx_conv, rx_conv) = channel();
        Self {
            job_id,
            src,
            edit,
            orig: None,
            conv: None,
            zoom: 0.0,
            status: "Working…".into(),
            last_opts: None,
            due: Some(Instant::now()),
            gen: 0,
            rx_orig,
            tx_conv,
            rx_conv,
            offsets: [Vec2::ZERO; 2],
            sync_to: [None, None],
            open: true,
        }
    }

    fn render(&mut self, ctx: &egui::Context, opts: ImageOptions) {
        self.gen += 1;
        self.status = "Encoding with current settings…".into();
        let (gen, src, edit, tx, ctx) = (self.gen, self.src.clone(), self.edit.clone(), self.tx_conv.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = images::render(&src, &opts, Some(&edit).filter(|e| e.active())).and_then(|r| {
                let img = images::load_for_display_bytes(&r.data)?;
                Ok((img, r.data.len(), format!("{}  {}", r.ext.to_uppercase(), r.note).trim().to_string()))
            });
            let _ = tx.send((gen, r));
            ctx.request_repaint();
        });
    }

    /// `opts` are the main window's live image options; the quality slider here edits them.
    /// Returns false once closed.
    pub fn show(&mut self, ctx: &egui::Context, opts: &mut ImageOptions) -> bool {
        if let Ok(r) = self.rx_orig.try_recv() {
            match r {
                Ok(img) => {
                    let dims = [img.width(), img.height()];
                    let size = std::fs::metadata(&self.src).map(|m| m.len()).unwrap_or(0);
                    self.orig = Some((texture(ctx, "pv-orig", &fit_texture(ctx, img)), dims, size));
                }
                Err(e) => self.status = format!("Can't preview: {e}"),
            }
        }
        while let Ok((gen, r)) = self.rx_conv.try_recv() {
            if gen != self.gen {
                continue;
            }
            match r {
                Ok((img, size, note)) => {
                    let dims = [img.width(), img.height()];
                    self.conv = Some((texture(ctx, "pv-conv", &fit_texture(ctx, img)), dims, size, note.clone()));
                    self.status = format!("{note}.  Nothing is saved until you press Convert in the main window.");
                }
                Err(e) => self.status = format!("Can't preview: {e}"),
            }
        }
        if self.last_opts.as_ref() != Some(opts) {
            self.last_opts = Some(opts.clone());
            self.due = Some(Instant::now() + Duration::from_millis(350));
        }
        if let Some(t) = self.due {
            if Instant::now() >= t {
                self.due = None;
                self.render(ctx, opts.clone());
            } else {
                ctx.request_repaint_after(t - Instant::now());
            }
        }
        let mut open = self.open;
        egui::Window::new(format!("Preview - {}", file_name(&self.src)))
            .id(Id::unique("preview"))
            .open(&mut open)
            .default_size(ctx.content_rect().size() * egui::vec2(0.94, 0.9))
            .max_size(ctx.content_rect().size() * 0.98)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(bold(file_name(&self.src), 16.0));
                    ui.add_space(16.0);
                    ui.label("Quality");
                    ui.add(egui::Slider::new(&mut opts.quality, 1..=100));
                    ui.add_space(16.0);
                    ui.label("Zoom");
                    let items = vec![(0.0f32, "Fit to window".to_string()), (1.0, "100%".to_string()), (2.0, "200%".to_string())];
                    combo(ui, "pvzoom", &mut self.zoom, &items, 130.0);
                });
                let h = (ui.available_height() - 48.0).max(200.0);
                ui.columns(2, |cols| {
                    for (i, col) in cols.iter_mut().enumerate() {
                        self.pane(col, i, h);
                    }
                });
                ui.horizontal(|ui| {
                    muted(ui, &self.status);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            self.open = false;
                        }
                    });
                });
            });
        self.open = self.open && open;
        self.open
    }

    fn pane(&mut self, ui: &mut Ui, i: usize, h: f32) {
        let p = pal(ui);
        let orig_w = self.orig.as_ref().map(|o| o.1[0]);
        let (tex, dims, label) = if i == 0 {
            match &self.orig {
                Some((t, d, s)) => (Some(t.clone()), *d, format!("ORIGINAL  ·  {}×{}  ·  {}", d[0], d[1], human_size(*s as f64))),
                None => (None, [0, 0], "ORIGINAL".into()),
            }
        } else {
            match &self.conv {
                Some((t, d, s, _)) => {
                    let old = self.orig.as_ref().map(|o| o.2).unwrap_or(0);
                    (Some(t.clone()), *d, format!("CONVERTED  ·  {}×{}  ·  {}  ({})", d[0], d[1], human_size(*s as f64), pct_text(*s as u64, old)))
                }
                None => (None, [0, 0], "CONVERTED".into()),
            }
        };
        ui.label(bold(label, 12.0).color(p.muted));
        let frame = egui::Frame::new().fill(p.surface2).corner_radius(10);
        frame.show(ui, |ui| {
            ui.set_min_size(Vec2::new(ui.available_width(), h - 30.0));
            let Some(tex) = tex else {
                ui.centered_and_justified(|ui| ui.spinner());
                return;
            };
            let natural = Vec2::new(dims[0] as f32, dims[1] as f32);
            if self.zoom == 0.0 {
                let avail = ui.available_size();
                let s = (avail.x / natural.x).min(avail.y / natural.y).min(1.0);
                ui.centered_and_justified(|ui| ui.add(egui::Image::new((tex.id(), natural * s))));
            } else {
                // compare at the same scale even if the converted image was resized
                let factor = if i == 1 { self.zoom * orig_w.map(|w| w as f32 / natural.x).unwrap_or(1.0) } else { self.zoom };
                let ppp = ui.ctx().pixels_per_point();
                let size = natural * factor / ppp;
                let mut sa = egui::ScrollArea::both().id_salt(("pvscroll", i)).auto_shrink([false, false]).max_height(h - 30.0);
                if let Some(o) = self.sync_to[i].take() {
                    sa = sa.scroll_offset(o);
                }
                let out = sa.show(ui, |ui| ui.add(egui::Image::new((tex.id(), size)).texture_options(egui::TextureOptions::NEAREST)));
                if (out.state.clamped_offset() - self.offsets[i]).length() > 0.5 {
                    self.sync_to[1 - i] = Some(out.state.clamped_offset());
                }
                self.offsets[i] = out.state.clamped_offset();
            }
        });
    }
}

// ======================================================================= video/audio trim & rotate

/// One audio track row in the editor.
#[derive(Clone, PartialEq)]
struct TrackRow {
    src: usize,
    info: media::AudioTrack,
    keep: bool,
    language: String,
    title: String,
    default: bool,
}

const LANGUAGES: &[(&str, &str)] = &[
    ("", "Unknown"),
    ("eng", "English"),
    ("jpn", "Japanese"),
    ("spa", "Spanish"),
    ("fra", "French"),
    ("deu", "German"),
    ("ita", "Italian"),
    ("por", "Portuguese"),
    ("rus", "Russian"),
    ("kor", "Korean"),
    ("zho", "Chinese"),
    ("hin", "Hindi"),
    ("ara", "Arabic"),
    ("nld", "Dutch"),
    ("pol", "Polish"),
    ("swe", "Swedish"),
    ("nor", "Norwegian"),
    ("dan", "Danish"),
    ("fin", "Finnish"),
    ("tur", "Turkish"),
    ("ukr", "Ukrainian"),
    ("ces", "Czech"),
    ("ell", "Greek"),
    ("heb", "Hebrew"),
    ("tha", "Thai"),
    ("vie", "Vietnamese"),
    ("ind", "Indonesian"),
];

fn language_name(code: &str) -> String {
    let c = code.to_lowercase();
    // common 2-letter and older codes files use
    let c = match c.as_str() {
        "en" => "eng",
        "ja" => "jpn",
        "es" => "spa",
        "fr" | "fre" => "fra",
        "de" | "ger" => "deu",
        "it" => "ita",
        "pt" => "por",
        "ru" => "rus",
        "ko" => "kor",
        "zh" | "chi" => "zho",
        "nl" | "dut" => "nld",
        x => x,
    };
    LANGUAGES.iter().find(|(k, _)| *k == c).map(|(_, n)| n.to_string()).unwrap_or_else(|| code.to_uppercase())
}

pub struct TrimDialog {
    pub job_id: u64,
    src: PathBuf,
    is_audio: bool,
    tracks: Vec<TrackRow>,
    /// the tracks as the file has them (to tell whether anything changed)
    tracks_orig: Vec<TrackRow>,
    listen_rx: Option<Receiver<Result<PathBuf, String>>>,
    listening: Option<usize>,
    /// "Use for all videos" was pressed: the track choice becomes the Video setting
    pub for_all: bool,
    /// how many audio tracks this file has
    pub track_count: usize,
    /// the all-videos track choice applies to this file
    shared: bool,
    duration: f64,
    start: String,
    end: String,
    rotate: i32,
    pos: f64,
    frame: Option<egui::TextureHandle>,
    frame_due: Option<Instant>,
    frame_rx: Option<Receiver<Option<image::RgbaImage>>>,
    error: String,
}

impl TrimDialog {
    /// `shared`: the track choice made for all videos (and how many tracks it's for), shown when it applies here.
    pub fn new(job_id: u64, src: PathBuf, kind: Kind, edit: &Edit, shared: Option<(&[media::TrackEdit], usize)>) -> Result<Self, String> {
        let info = media::probe_cached(&src).map_err(|e| match e {
            media::MediaError::Failed(s) => s,
            media::MediaError::Cancelled => String::new(),
        })?;
        let f = |v: f64| if v > 0.0 { fmt_time(v) } else { String::new() };
        let found = if kind == Kind::Video { media::audio_tracks(&src).unwrap_or_default() } else { vec![] };
        let tracks_orig: Vec<TrackRow> = found
            .into_iter()
            .enumerate()
            .map(|(i, t)| TrackRow { src: i, language: t.language.clone(), title: t.title.clone(), default: t.default, keep: true, info: t })
            .collect();
        let applies = shared.filter(|(t, n)| edit.tracks.is_none() && *n == tracks_orig.len() && t.iter().all(|k| k.src < *n)).map(|(t, _)| t.to_vec());
        let shared_on = applies.is_some();
        let n_tracks = tracks_orig.len();
        let chosen = edit.tracks.clone().or(applies);
        // earlier edits: kept tracks in their order, then the removed ones
        let tracks = match &chosen {
            None => tracks_orig.clone(),
            Some(kept) => {
                let mut rows: Vec<TrackRow> = kept
                    .iter()
                    .filter_map(|k| tracks_orig.get(k.src).map(|o| TrackRow { language: k.language.clone(), title: k.title.clone(), default: k.default, keep: true, ..o.clone() }))
                    .collect();
                for o in &tracks_orig {
                    if !kept.iter().any(|k| k.src == o.src) {
                        rows.push(TrackRow { keep: false, ..o.clone() });
                    }
                }
                rows
            }
        };
        Ok(Self {
            job_id,
            src,
            is_audio: kind == Kind::Audio,
            tracks,
            tracks_orig,
            listen_rx: None,
            listening: None,
            for_all: false,
            track_count: n_tracks,
            shared: shared_on,
            duration: info.duration,
            start: f(edit.start),
            end: f(edit.end),
            rotate: edit.rotate,
            pos: edit.start,
            frame: None,
            frame_due: Some(Instant::now()),
            frame_rx: None,
            error: String::new(),
        })
    }

    fn times(&self) -> Option<(f64, f64)> {
        let s = if self.start.trim().is_empty() { Some(0.0) } else { parse_time(&self.start) }?;
        let mut e = if self.end.trim().is_empty() { Some(0.0) } else { parse_time(&self.end) }?;
        if self.duration > 0.0 && e >= self.duration - 0.05 {
            e = 0.0;
        }
        Some((s, e))
    }

    /// The kept tracks as shown, with their labels (for "Use for all videos").
    fn kept_rows(&self) -> Vec<media::TrackEdit> {
        self.tracks.iter().filter(|t| t.keep).map(|t| media::TrackEdit { src: t.src, language: t.language.clone(), title: t.title.clone(), default: t.default }).collect()
    }

    /// What the track editor asks for: None when the tracks are left as the file has them.
    fn track_edit(&self) -> Option<Vec<media::TrackEdit>> {
        if self.tracks == self.tracks_orig {
            return None;
        }
        Some(
            self.tracks
                .iter()
                .filter(|t| t.keep)
                .map(|t| media::TrackEdit { src: t.src, language: t.language.clone(), title: t.title.clone(), default: t.default })
                .collect(),
        )
    }

    fn track_rows(&mut self, ui: &mut Ui, pos: f64) {
        let p = pal(ui);
        let n = self.tracks.len();
        let (mut swap, mut make_default, mut listen) = (None, None, None);
        for i in 0..n {
            let busy = self.listening.is_some();
            let t = &mut self.tracks[i];
            ui.horizontal(|ui| {
                ui.checkbox(&mut t.keep, "").on_hover_text(if t.keep { "Untick to remove this track" } else { "Removed: tick to keep it" });
                ui.label(RichText::new(format!("{}", i + 1)).strong().color(if t.keep { p.text } else { p.muted }));
                if ui.add_enabled(i > 0, egui::Button::new("▲").small()).on_hover_text("Move up").clicked() {
                    swap = Some((i, i - 1));
                }
                if ui.add_enabled(i + 1 < n, egui::Button::new("▼").small()).on_hover_text("Move down").clicked() {
                    swap = Some((i, i + 1));
                }
                ui.add_enabled_ui(t.keep, |ui| {
                    let summary = t.info.summary();
                    let src_no = t.src + 1;
                    ui.allocate_ui_with_layout(egui::vec2(250.0, 22.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_width(250.0);
                        ui.add(egui::Label::new(RichText::new(summary).color(p.muted)).truncate()).on_hover_text(format!("Track {src_no} in the original file"));
                    });
                    let shown = if t.language.is_empty() { "Unknown".to_string() } else { language_name(&t.language) };
                    egui::ComboBox::from_id_salt(("track-lang", t.src)).width(120.0).selected_text(shown).show_ui(ui, |ui| {
                        for (code, name) in LANGUAGES {
                            ui.selectable_value(&mut t.language, code.to_string(), *name);
                        }
                    });
                    ui.add(egui::TextEdit::singleline(&mut t.title).hint_text("Name, e.g. Commentary").desired_width(200.0));
                    if ui.radio(t.default, "Default").on_hover_text("The track players start with").clicked() {
                        make_default = Some(i);
                    }
                    let label = if self.listening == Some(i) { "…" } else { "▶" };
                    if ui.add_enabled(!busy, egui::Button::new(label)).on_hover_text("Listen to 15 seconds of this track from the slider position").clicked() {
                        listen = Some(i);
                    }
                });
            });
        }
        if let Some((a, b)) = swap {
            self.tracks.swap(a, b);
        }
        if let Some(d) = make_default {
            for (i, t) in self.tracks.iter_mut().enumerate() {
                t.default = i == d;
            }
        }
        if let Some(i) = listen {
            let (tx, rx) = channel();
            let (src, track, ctx) = (self.src.clone(), self.tracks[i].src, ui.ctx().clone());
            std::thread::spawn(move || {
                let out = std::env::temp_dir().join(format!("File Converter track {} sample.m4a", track + 1));
                let _ = tx.send(media::audio_sample(&src, track, pos, &out).map(|_| out));
                ctx.request_repaint();
            });
            self.listen_rx = Some(rx);
            self.listening = Some(i);
        }
    }

    fn summary(&self) -> String {
        let tracks = match self.track_edit() {
            Some(t) if t.is_empty() => " · no sound".to_string(),
            Some(t) => format!(" · {} of {} audio tracks kept", t.len(), self.tracks.len()),
            None => String::new(),
        };
        self.time_summary() + &tracks
    }

    fn time_summary(&self) -> String {
        match self.times() {
            None => "Times look like 1:05 or 0:12.5".into(),
            Some((s, e)) if e > 0.0 && e <= s => "The end must be after the start.".into(),
            Some((s, e)) if s > 0.0 || e > 0.0 => format!("New length: {}", fmt_time((if e > 0.0 { e } else { self.duration }) - s)),
            _ => if self.is_audio { "Whole file".into() } else { "Whole video".into() },
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome<Edit> {
        let mut out = Outcome::Open;
        // live frame at the slider position (fetched with FFmpeg in the background)
        if !self.is_audio {
            if let Some(rx) = &self.frame_rx {
                if let Ok(img) = rx.try_recv() {
                    if let Some(img) = img {
                        self.frame = Some(texture(ctx, "trim-frame", &img));
                    }
                    self.frame_rx = None;
                }
            }
            if let Some(t) = self.frame_due {
                if Instant::now() >= t && self.frame_rx.is_none() {
                    self.frame_due = None;
                    let (tx, rx) = channel();
                    let (src, pos, c) = (self.src.clone(), self.pos, ctx.clone());
                    std::thread::spawn(move || {
                        let _ = tx.send(media::frame_at(&src, pos, 960));
                        c.request_repaint();
                    });
                    self.frame_rx = Some(rx);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(60));
                }
            }
        }
        if let Some(rx) = &self.listen_rx {
            if let Ok(r) = rx.try_recv() {
                self.listen_rx = None;
                self.listening = None;
                match r {
                    Ok(path) => winutil::open_path(&path),
                    Err(e) => self.error = e,
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        Modal::new(Id::unique("trim")).show(ctx, |ui| {
            let p = pal(ui);
            ui.set_width(940.0);
            title(ui, &file_name(&self.src));
            // room for the track list on smaller screens
            let rows_h = if self.tracks.is_empty() { 0.0 } else { 120.0 + self.tracks.len() as f32 * 32.0 };
            let view_h = if self.is_audio { 80.0 } else { (ctx.content_rect().height() - 420.0 - rows_h).clamp(200.0, 420.0) };
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), view_h), Sense::hover());
            ui.painter().rect_filled(rect, 10.0, Color32::BLACK);
            if self.is_audio {
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, format!("♪  {}", file_name(&self.src)), egui::FontId::proportional(16.0), Color32::WHITE);
            } else if let Some(tex) = &self.frame {
                let sz = tex.size_vec2();
                let turned = self.rotate % 180 != 0;
                let shown = if turned { Vec2::new(sz.y, sz.x) } else { sz };
                let s = ((rect.width() - 8.0) / shown.x).min((rect.height() - 8.0) / shown.y);
                let draw = Rect::from_center_size(rect.center(), sz * s);
                egui::Image::new((tex.id(), sz * s))
                    .rotate(self.rotate as f32 * std::f32::consts::PI / 180.0, Vec2::splat(0.5))
                    .paint_at(ui, draw);
            } else {
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Loading preview…", egui::FontId::proportional(14.0), Color32::GRAY);
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().slider_width = ui.available_width() - 140.0;
                let r = ui.add(egui::Slider::new(&mut self.pos, 0.0..=self.duration.max(0.1)).show_value(false));
                if r.changed() {
                    self.frame_due = Some(Instant::now() + Duration::from_millis(120));
                }
                muted(ui, &format!("{} / {}", fmt_time((self.pos * 10.0).round() / 10.0), fmt_time(self.duration)));
            });
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Trim");
                ui.horizontal(|ui| {
                    ui.label("Start");
                    ui.add(egui::TextEdit::singleline(&mut self.start).hint_text("0:00").desired_width(100.0).align(egui::Align2::CENTER_TOP));
                    if ui.button("Set to current").clicked() {
                        self.start = fmt_time((self.pos * 10.0).round() / 10.0);
                    }
                    ui.add_space(24.0);
                    ui.label("End");
                    let ph = if self.duration > 0.0 { fmt_time(self.duration) } else { "end".into() };
                    ui.add(egui::TextEdit::singleline(&mut self.end).hint_text(ph).desired_width(100.0).align(egui::Align2::CENTER_TOP));
                    if ui.button("Set to current").clicked() {
                        self.end = fmt_time((self.pos * 10.0).round() / 10.0);
                    }
                });
                if self.is_audio {
                    hint(ui, "The cut is exact. It's applied when the file is converted.");
                } else {
                    section(ui, "Rotate");
                    ui.horizontal(|ui| {
                        if ui.button("↺  Left").clicked() {
                            self.rotate = (self.rotate + 270) % 360;
                        }
                        if ui.button("↻  Right").clicked() {
                            self.rotate = (self.rotate + 90) % 360;
                        }
                        ui.label(match self.rotate {
                            90 => "Rotated 90° right",
                            180 => "Upside down (180°)",
                            270 => "Rotated 90° left",
                            _ => "Not rotated",
                        });
                    });
                    hint(ui, "Lossless: nothing is re-encoded. Cuts start at the nearest keyframe, so a clip can begin up to a couple of seconds early. Rotation is saved as MP4/MOV orientation info.");
                }
            });
            if !self.tracks.is_empty() {
                card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        section(ui, "Audio tracks");
                        muted(ui, &format!("{} in this file", self.tracks.len()));
                    });
                    let pos = self.pos;
                    self.track_rows(ui, pos);
                    hint(ui, "Copied as they are, with no quality loss. Players list them in this order and start with the default one. MKV keeps names and languages for every track; MP4/MOV keep them too, but some players only show the language.");
                    if self.shared {
                        ui.label(RichText::new("This is the track choice set for all videos.").color(p.accent));
                    }
                });
            }
            if !self.error.is_empty() {
                ui.colored_label(p.danger, &self.error);
            }
            ui.horizontal(|ui| {
                muted(ui, &self.summary());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_small(ui, "  Apply  ").clicked() {
                        match self.times() {
                            Some((s, e)) if !(e > 0.0 && e <= s) => out = Outcome::Done(Edit { start: s, end: e, rotate: self.rotate, tracks: self.track_edit() }),
                            _ => self.error = "Check the start and end times.".into(),
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        out = Outcome::Closed;
                    }
                    if !self.tracks.is_empty()
                        && ui
                            .button("Use for all videos")
                            .on_hover_text(format!(
                                "Apply these audio tracks (which to keep, their order, names, languages and default) to every video in the list with {} audio tracks, now and later. Saving a preset keeps it too. Trim and rotation stay for this video only.",
                                self.tracks.len()
                            ))
                            .clicked()
                    {
                        match self.times() {
                            Some((s, e)) if !(e > 0.0 && e <= s) => {
                                self.for_all = true;
                                out = Outcome::Done(Edit { start: s, end: e, rotate: self.rotate, tracks: Some(self.kept_rows()) });
                            }
                            _ => self.error = "Check the start and end times.".into(),
                        }
                    }
                    if ui.button("Reset").clicked() {
                        self.start.clear();
                        self.end.clear();
                        self.rotate = 0;
                        self.tracks = self.tracks_orig.clone();
                    }
                });
            });
        });
        out
    }
}

// ======================================================================= picture edit (optional)

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    New,
    Move,
    Corner(u8), // 0 tl, 1 tr, 2 bl, 3 br
}

pub struct ImageEditDialog {
    pub job_id: u64,
    src: PathBuf,
    base: image::DynamicImage,
    full: (u32, u32),
    rotate: u32,
    flip_h: bool,
    flip_v: bool,
    crop: Option<[f64; 4]>,
    aspect: f64, // 0 = free, -1 = original
    tex: Option<egui::TextureHandle>,
    dirty: bool,
    drag: Option<(Drag, Pos2, Rect)>,
}

const HANDLE: f32 = 9.0;

impl ImageEditDialog {
    pub fn new(job_id: u64, src: PathBuf, e: &ImageEdit) -> Result<Self, String> {
        let img = images::load_for_display_path(&src)?;
        let full = img.dimensions();
        let base = image::DynamicImage::ImageRgba8(img).thumbnail(1600, 1600);
        Ok(Self { job_id, src, base, full, rotate: e.rotate, flip_h: e.flip_h, flip_v: e.flip_v, crop: e.crop, aspect: 0.0, tex: None, dirty: true, drag: None })
    }

    fn display(&self) -> image::DynamicImage {
        images::apply_edit(self.base.clone(), Some(&ImageEdit { rotate: self.rotate, flip_h: self.flip_h, flip_v: self.flip_v, crop: None }))
    }

    fn rotate_by(&mut self, delta: i32) {
        // with exactly one flip active, the picture's rotation runs the other way round
        let step = if self.flip_h != self.flip_v { -delta } else { delta };
        self.rotate = ((self.rotate as i32 + step).rem_euclid(360)) as u32;
        if let Some([x0, y0, x1, y1]) = self.crop {
            self.crop = Some(if delta > 0 { [1.0 - y1, x0, 1.0 - y0, x1] } else { [y0, 1.0 - x1, y1, 1.0 - x0] });
        }
        self.dirty = true;
    }

    fn flip(&mut self, horizontal: bool) {
        if horizontal {
            self.flip_h = !self.flip_h;
            if let Some(c) = self.crop {
                self.crop = Some([1.0 - c[2], c[1], 1.0 - c[0], c[3]]);
            }
        } else {
            self.flip_v = !self.flip_v;
            if let Some(c) = self.crop {
                self.crop = Some([c[0], 1.0 - c[3], c[2], 1.0 - c[1]]);
            }
        }
        self.dirty = true;
    }

    fn ratio(&self) -> f64 {
        if self.aspect == -1.0 {
            let d = self.display();
            d.width() as f64 / d.height() as f64
        } else {
            self.aspect
        }
    }

    /// Fit the largest centred box of the chosen aspect ratio.
    fn apply_aspect(&mut self) {
        let a = self.ratio();
        if a <= 0.0 {
            return;
        }
        let d = self.display();
        let (w, h) = (d.width() as f64, d.height() as f64);
        let (cw, ch) = if w / h > a { (h * a / w, 1.0) } else { (1.0, w / a / h) };
        self.crop = Some([(1.0 - cw) / 2.0, (1.0 - ch) / 2.0, (1.0 + cw) / 2.0, (1.0 + ch) / 2.0]);
    }

    fn info(&self) -> String {
        let (mut w, mut h) = self.full;
        if self.rotate == 90 || self.rotate == 270 {
            std::mem::swap(&mut w, &mut h);
        }
        if let Some(c) = self.crop {
            w = ((c[2] - c[0]) * w as f64).round() as u32;
            h = ((c[3] - c[1]) * h as f64).round() as u32;
        }
        let e = ImageEdit { rotate: self.rotate, flip_h: self.flip_h, flip_v: self.flip_v, crop: self.crop };
        format!("Result: {w} × {h} px   ·   {}", if e.active() { e.describe() } else { "no changes".into() })
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome<ImageEdit> {
        if self.dirty {
            self.tex = Some(texture(ctx, "img-edit", &self.display().to_rgba8()));
            self.dirty = false;
        }
        let mut out = Outcome::Open;
        Modal::new(Id::unique("img-edit")).show(ctx, |ui| {
            ui.set_width(980.0);
            title(ui, &file_name(&self.src));
            muted(ui, "Optional: drag on the picture to crop. Leave it as it is to keep the whole picture.");
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 520.0), Sense::click_and_drag());
            self.canvas(ui, rect, &resp);
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if ui.button("↺  Rotate left").clicked() {
                        self.rotate_by(-90);
                    }
                    if ui.button("↻  Rotate right").clicked() {
                        self.rotate_by(90);
                    }
                    if ui.button("⇋  Flip horizontal").clicked() {
                        self.flip(true);
                    }
                    if ui.button("⇵  Flip vertical").clicked() {
                        self.flip(false);
                    }
                    ui.label("   Crop shape");
                    let items: Vec<(f64, String)> = [
                        (0.0, "Free"), (-1.0, "Original"), (1.0, "Square 1:1"), (4.0 / 3.0, "4:3"), (1.5, "3:2"),
                        (16.0 / 9.0, "16:9"), (9.0 / 16.0, "9:16 (phone)"), (0.8, "4:5 (Instagram)"),
                    ]
                    .iter()
                    .map(|(v, l)| (*v, l.to_string()))
                    .collect();
                    if combo(ui, "aspect", &mut self.aspect, &items, 150.0) && self.aspect != 0.0 {
                        self.apply_aspect();
                    }
                    if ghost(ui, "Clear crop").clicked() {
                        self.crop = None;
                        self.aspect = 0.0;
                    }
                });
            });
            ui.horizontal(|ui| {
                muted(ui, &self.info());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_small(ui, "  Apply  ").clicked() {
                        let crop = self.crop.map(|c| c.map(|v| (v * 100000.0).round() / 100000.0));
                        out = Outcome::Done(ImageEdit { rotate: self.rotate, flip_h: self.flip_h, flip_v: self.flip_v, crop });
                    }
                    if ui.button("Cancel").clicked() {
                        out = Outcome::Closed;
                    }
                    if ui.button("Reset all").clicked() {
                        self.rotate = 0;
                        self.flip_h = false;
                        self.flip_v = false;
                        self.crop = None;
                        self.aspect = 0.0;
                        self.dirty = true;
                    }
                });
            });
        });
        out
    }

    fn area(&self, rect: Rect) -> Rect {
        let Some(t) = &self.tex else { return Rect::NOTHING };
        let r = rect.shrink(8.0);
        let s = t.size_vec2();
        let k = (r.width() / s.x).min(r.height() / s.y);
        Rect::from_center_size(r.center(), s * k)
    }

    fn crop_box(&self, a: Rect) -> Option<Rect> {
        let [x0, y0, x1, y1] = self.crop?;
        Some(Rect::from_min_max(
            Pos2::new(a.left() + x0 as f32 * a.width(), a.top() + y0 as f32 * a.height()),
            Pos2::new(a.left() + x1 as f32 * a.width(), a.top() + y1 as f32 * a.height()),
        ))
    }

    fn hit(&self, a: Rect, pt: Pos2) -> Option<Drag> {
        let b = self.crop_box(a)?;
        for (i, c) in [b.left_top(), b.right_top(), b.left_bottom(), b.right_bottom()].iter().enumerate() {
            if (pt.x - c.x).abs() <= HANDLE && (pt.y - c.y).abs() <= HANDLE {
                return Some(Drag::Corner(i as u8));
            }
        }
        b.contains(pt).then_some(Drag::Move)
    }

    fn canvas(&mut self, ui: &mut Ui, rect: Rect, resp: &egui::Response) {
        let a = self.area(rect);
        let painter = ui.painter_at(rect);
        if let Some(t) = &self.tex {
            painter.image(t.id(), a, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
        // interaction
        if let Some(pt) = resp.hover_pos() {
            if self.drag.is_none() {
                ui.ctx().set_cursor_icon(match self.hit(a, pt) {
                    Some(Drag::Corner(0 | 3)) => CursorIcon::ResizeNwSe,
                    Some(Drag::Corner(_)) => CursorIcon::ResizeNeSw,
                    Some(Drag::Move) => CursorIcon::Move,
                    _ => CursorIcon::Crosshair,
                });
            }
        }
        if resp.drag_started() {
            if let Some(pt) = resp.interact_pointer_pos() {
                if a.expand(10.0).contains(pt) {
                    let mode = self.hit(a, pt).unwrap_or(Drag::New);
                    self.drag = Some((mode, pt, self.crop_box(a).unwrap_or(Rect::NOTHING)));
                }
            }
        }
        if resp.dragged() {
            if let (Some((mode, start, b)), Some(pt)) = (self.drag, resp.interact_pointer_pos()) {
                let clamp = |q: Pos2| Pos2::new(q.x.clamp(a.left(), a.right()), q.y.clamp(a.top(), a.bottom()));
                let pt = clamp(pt);
                let r = if mode == Drag::Move {
                    let d = pt - start;
                    let mut r = b.translate(d);
                    let dx = r.left().clamp(a.left(), a.right() - r.width()) - r.left();
                    let dy = r.top().clamp(a.top(), a.bottom() - r.height()) - r.top();
                    r = r.translate(Vec2::new(dx, dy));
                    r
                } else {
                    let anchor = match mode {
                        Drag::New => clamp(start),
                        Drag::Corner(0) => b.right_bottom(),
                        Drag::Corner(1) => b.left_bottom(),
                        Drag::Corner(2) => b.right_top(),
                        _ => b.left_top(),
                    };
                    let (mut w, mut h) = (pt.x - anchor.x, pt.y - anchor.y);
                    let ratio = self.ratio() as f32;
                    if ratio > 0.0 {
                        if w.abs() / h.abs().max(1e-6) > ratio {
                            w = h.abs() * ratio * w.signum();
                        } else {
                            h = w.abs() / ratio * h.signum();
                        }
                    }
                    Rect::from_two_pos(anchor, Pos2::new(anchor.x + w, anchor.y + h)).intersect(a)
                };
                if r.width() > 4.0 && r.height() > 4.0 {
                    self.crop = Some([
                        ((r.left() - a.left()) / a.width()) as f64,
                        ((r.top() - a.top()) / a.height()) as f64,
                        ((r.right() - a.left()) / a.width()) as f64,
                        ((r.bottom() - a.top()) / a.height()) as f64,
                    ]);
                }
            }
        }
        if resp.drag_stopped() {
            self.drag = None;
        }
        // shade outside the crop, thirds, handles
        if let Some(b) = self.crop_box(a) {
            let shade = Color32::from_black_alpha(140);
            painter.rect_filled(Rect::from_min_max(a.left_top(), Pos2::new(a.right(), b.top())), 0.0, shade);
            painter.rect_filled(Rect::from_min_max(Pos2::new(a.left(), b.bottom()), a.right_bottom()), 0.0, shade);
            painter.rect_filled(Rect::from_min_max(Pos2::new(a.left(), b.top()), Pos2::new(b.left(), b.bottom())), 0.0, shade);
            painter.rect_filled(Rect::from_min_max(Pos2::new(b.right(), b.top()), Pos2::new(a.right(), b.bottom())), 0.0, shade);
            let thin = Stroke::new(1.0, Color32::from_white_alpha(90));
            for i in 1..3 {
                let x = b.left() + b.width() * i as f32 / 3.0;
                let y = b.top() + b.height() * i as f32 / 3.0;
                painter.line_segment([Pos2::new(x, b.top()), Pos2::new(x, b.bottom())], thin);
                painter.line_segment([Pos2::new(b.left(), y), Pos2::new(b.right(), y)], thin);
            }
            painter.rect_stroke(b, 0.0, Stroke::new(2.0, Color32::WHITE), StrokeKind::Middle);
            for c in [b.left_top(), b.right_top(), b.left_bottom(), b.right_bottom()] {
                painter.rect_filled(Rect::from_center_size(c, Vec2::splat(HANDLE)), 0.0, Color32::WHITE);
            }
        }
    }
}

// ======================================================================= history

pub struct HistoryDialog {
    entries: Vec<history::Entry>,
    selected: HashSet<String>,
    status: String,
}

impl HistoryDialog {
    pub fn new() -> Self {
        let mut d = Self { entries: vec![], selected: HashSet::new(), status: String::new() };
        d.load();
        d
    }

    fn load(&mut self) {
        self.entries = history::load();
        let n = self.entries.len();
        self.status = if n > 0 { format!("{n} conversion{}", plural(n)) } else { "Nothing converted yet.".into() };
    }

    fn sel(&self) -> Vec<history::Entry> {
        self.entries.iter().filter(|e| self.selected.contains(&e.id)).cloned().collect()
    }

    fn undo(&mut self, entries: Vec<history::Entry>, hwnd: Hwnd) {
        let entries: Vec<history::Entry> = entries.into_iter().filter(|e| !e.undone).collect();
        if entries.is_empty() {
            self.status = "Nothing to undo there.".into();
            return;
        }
        let restore: usize = entries.iter().filter(|e| e.recycled).map(|e| e.sources.len()).sum();
        let mut msg = format!("Move {} converted file{} to the Recycle Bin", entries.len(), plural(entries.len()));
        if restore > 0 {
            msg.push_str(&format!(" and restore {restore} original{}?", plural(restore)));
        } else {
            msg.push('?');
        }
        if !hwnd.ask(&msg) {
            return;
        }
        let ids = entries.iter().map(|e| e.id.clone()).collect();
        let (removed, restored, problems) = history::undo(&ids);
        self.load();
        let mut text = format!("Undone: removed {removed} result{}", plural(removed));
        if restored > 0 {
            text.push_str(&format!(", restored {restored} original{}", plural(restored)));
        }
        if problems.is_empty() {
            text.push('.');
        } else {
            text.push_str(&format!(".  {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")));
        }
        self.status = text;
    }

    pub fn show(&mut self, ctx: &egui::Context, hwnd: Hwnd) -> Outcome<()> {
        let mut out = Outcome::Open;
        Modal::new(Id::unique("history")).show(ctx, |ui| {
            let p = pal(ui);
            ui.set_width(1060.0);
            title(ui, "History");
            muted(ui, "Your last 500 conversions. Undo moves the converted files to the Recycle Bin and puts back originals that were moved to the Recycle Bin.");
            let mut reveal_first = false;
            egui::Frame::new().fill(p.surface).corner_radius(10).inner_margin(8).show(ui, |ui| {
                ui.set_height(440.0);
                egui_extras::TableBuilder::new(ui)
                    .sense(Sense::click())
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(egui_extras::Column::exact(130.0))
                    .column(egui_extras::Column::remainder().clip(true))
                    .column(egui_extras::Column::remainder().clip(true))
                    .column(egui_extras::Column::exact(220.0).clip(true))
                    .column(egui_extras::Column::exact(90.0))
                    .auto_shrink([false, false])
                    .header(24.0, |mut h| {
                        for t in ["When", "Original", "Result", "Size", ""] {
                            h.col(|ui| {
                                ui.label(RichText::new(t).color(p.muted).strong());
                            });
                        }
                    })
                    .body(|body| {
                        body.rows(30.0, self.entries.len(), |mut row| {
                            let e = &self.entries[row.index()];
                            row.set_selected(self.selected.contains(&e.id));
                            let orig = format!(
                                "{}{}",
                                file_name(Path::new(e.sources.first().map(String::as_str).unwrap_or(""))),
                                if e.sources.len() > 1 { format!("  (+{} more)", e.sources.len() - 1) } else { String::new() }
                            );
                            let size = if e.size_in > 0 {
                                format!("{} → {}  {}", human_size(e.size_in as f64), human_size(e.size_out as f64), pct_text(e.size_out, e.size_in))
                            } else {
                                human_size(e.size_out as f64)
                            };
                            let state = if e.undone { "Undone" } else if Path::new(&e.out).exists() { "" } else { "Result gone" };
                            row.col(|ui| {
                                ui.label(&e.time);
                            });
                            row.col(|ui| {
                                ui.add(egui::Label::new(orig).truncate().selectable(false).sense(Sense::hover())).on_hover_text(e.sources.join("\n"));
                            });
                            row.col(|ui| {
                                let tip = if e.note.is_empty() { e.out.clone() } else { format!("{}\n{}", e.out, e.note) };
                                ui.add(egui::Label::new(file_name(Path::new(&e.out))).truncate().selectable(false).sense(Sense::hover())).on_hover_text(tip);
                            });
                            row.col(|ui| {
                                ui.label(size);
                            });
                            row.col(|ui| {
                                ui.label(RichText::new(state).color(p.muted));
                            });
                            let r = row.response();
                            if r.clicked() {
                                let ctrl = r.ctx.input(|i| i.modifiers.command);
                                if !ctrl {
                                    self.selected.clear();
                                }
                                if !self.selected.remove(&e.id) || !ctrl {
                                    self.selected.insert(e.id.clone());
                                }
                            }
                            if r.double_clicked() {
                                self.selected.clear();
                                self.selected.insert(e.id.clone());
                                reveal_first = true;
                            }
                        });
                    });
            });
            muted(ui, &self.status);
            ui.horizontal(|ui| {
                if ui.button("Open result").clicked() {
                    for e in self.sel().iter().take(5) {
                        winutil::open_path(Path::new(&e.out));
                    }
                }
                if ui.button("Show in folder").clicked() || reveal_first {
                    if let Some(e) = self.sel().first() {
                        let out = PathBuf::from(&e.out);
                        winutil::reveal(if out.exists() { &out } else { Path::new(e.sources.first().map(String::as_str).unwrap_or("")) });
                    }
                }
                if ui.button("Copy result").clicked() {
                    let outs: Vec<PathBuf> = self.sel().iter().map(|e| PathBuf::from(&e.out)).collect();
                    let what = crate::clip::copy_files(&outs);
                    self.status = if what.is_empty() { "Those results no longer exist.".into() } else { format!("Copied {what}. Paste it anywhere with Ctrl+V.") };
                }
                if ui.button("Undo selected").clicked() {
                    let s = self.sel();
                    self.undo(s, hwnd);
                }
                if ui.button("Undo whole batch").clicked() {
                    let batches: HashSet<String> = self.sel().into_iter().map(|e| e.batch).collect();
                    let all: Vec<history::Entry> = self.entries.iter().filter(|e| batches.contains(&e.batch)).cloned().collect();
                    self.undo(all, hwnd);
                }
                if ghost(ui, "Clear history").clicked() && hwnd.ask("Clear the history list? Your files aren't touched.") {
                    history::clear();
                    self.load();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_small(ui, "  Close  ").clicked() {
                        out = Outcome::Closed;
                    }
                });
            });
        });
        out
    }
}
