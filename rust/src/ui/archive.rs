//! The Archive compression window: choose folders and options, scan, review, run, and read the report.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use egui::{Id, Modal, RichText, Ui};

use crate::archive::{self, Action, Archive, Phase, State, ORIGINALS_DIR};
use crate::dupes::{DupPhase, DupState, Dupes};
use crate::formats::{file_name, human_size, plural};
use crate::media;
use crate::settings::{ArchiveOptions, Settings};
use crate::ui::dialogs::Outcome;
use crate::ui::{bold, card, chips, combo, ghost, hint, info_box, muted, pal, primary, section, texture, Hwnd};
use crate::winutil;

pub struct ArchiveDialog {
    o: ArchiveOptions,
    encoders: Option<Vec<media::Encoder>>,
    /// FFmpeg can measure quality (VMAF)
    vmaf: bool,
    enc_rx: Option<Receiver<(Vec<media::Encoder>, bool)>>,
    message: String,
    startup: bool,
    dupes: Dupes,
    /// the run history screen, when open
    history: Option<Vec<archive::RunInfo>>,
    /// trying one file before the run
    preview: Option<PreviewView>,
    /// similar-photo thumbnails
    thumbs: std::collections::HashMap<std::path::PathBuf, egui::TextureHandle>,
    last_state: Option<State>,
    /// test hook: open the preview of this kind as soon as the scan is ready
    pub auto_preview: Option<Action>,
    /// a folder dropped on the window: scan it once, without adding it to the list
    pub pending_scan: Option<std::path::PathBuf>,
    /// the folder of a one-time scan, while its results are shown
    once: Option<std::path::PathBuf>,
    /// keys pressed this frame (only when no text box has the focus)
    keys: Keys,
}

/// Keyboard shortcuts for this frame.
#[derive(Default, Clone, Copy)]
struct Keys {
    enter: bool,
    space: bool,
    left: bool,
    right: bool,
    k: bool,
}

/// Space chart colours per SPACE_KINDS (checked for colour-blind separation on each theme's surface).
fn kind_colors(dark: bool) -> [egui::Color32; 6] {
    use egui::Color32 as C;
    if dark {
        [C::from_rgb(0x39, 0x87, 0xe5), C::from_rgb(0xd9, 0x59, 0x26), C::from_rgb(0x19, 0x9e, 0x70), C::from_rgb(0xc9, 0x85, 0x00), C::from_rgb(0xd5, 0x51, 0x81), C::from_rgb(0x6b, 0x70, 0x80)]
    } else {
        [C::from_rgb(0x2a, 0x78, 0xd6), C::from_rgb(0xeb, 0x68, 0x34), C::from_rgb(0x1b, 0xaf, 0x7a), C::from_rgb(0xed, 0xa1, 0x00), C::from_rgb(0xe8, 0x7b, 0xa4), C::from_rgb(0xa0, 0xa4, 0xad)]
    }
}

/// The preview screen: one file of a kind, compressed with the current settings.
struct PreviewView {
    action: Action,
    /// which file of that kind (biggest first)
    nth: usize,
    item: archive::Item,
    rx: Option<Receiver<Result<archive::Preview, String>>>,
    result: Option<archive::Preview>,
    tex: Option<[(egui::TextureHandle, [u32; 2]); 2]>,
    error: String,
    zoom: bool,
    offsets: [egui::Vec2; 2],
    sync_to: [Option<egui::Vec2>; 2],
    /// settings the shown result was made with
    made_with: ArchiveOptions,
}

fn pct(new: u64, old: u64) -> i64 {
    if old == 0 {
        0
    } else {
        ((old as f64 - new as f64) / old as f64 * 100.0).round() as i64
    }
}

fn count(n: usize) -> String {
    // 12345 -> "12,345"
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl ArchiveDialog {
    pub fn new(ctx: &egui::Context, o: ArchiveOptions) -> Self {
        let c = ctx.clone();
        let dupes = Dupes::new(move || c.request_repaint());
        let mut d = Self {
            o,
            encoders: None,
            vmaf: false,
            enc_rx: None,
            message: String::new(),
            startup: winutil::startup_enabled(),
            dupes,
            history: None,
            preview: None,
            thumbs: Default::default(),
            last_state: None,
            auto_preview: None,
            pending_scan: None,
            once: None,
            keys: Keys::default(),
        };
        if media::find_ffmpeg().is_some() {
            let (tx, rx) = channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send((media::archive_encoders(), media::has_vmaf()));
                ctx.request_repaint();
            });
            d.enc_rx = Some(rx);
        } else {
            d.encoders = Some(vec![]);
        }
        d
    }

    /// Look for identical files (or, with `similar`, similar photos) in the archive folders.
    pub fn find_duplicates(&mut self, similar: bool) {
        let roots: Vec<std::path::PathBuf> = self.o.folders.iter().map(std::path::PathBuf::from).filter(|p| p.is_dir()).collect();
        if !roots.is_empty() {
            self.message.clear();
            self.thumbs.clear();
            self.dupes.scan(roots, similar);
        }
    }

    /// Open the preview for the `nth` biggest file of a kind from the scan.
    /// test hook: show the history screen
    pub fn open_history(&mut self) {
        self.history = Some(archive::history());
    }

    pub fn open_preview(&mut self, ctx: &egui::Context, st: &State, action: Action, nth: usize) {
        let Some(scan) = &st.scan else { return };
        let mut items: Vec<&archive::Item> = scan.items.iter().filter(|i| i.action == action).collect();
        if items.is_empty() {
            return;
        }
        items.sort_by(|a, b| b.size.cmp(&a.size));
        let item = items[nth % items.len()].clone();
        let mut pv = PreviewView {
            action,
            nth: nth % items.len(),
            item,
            rx: None,
            result: None,
            tex: None,
            error: String::new(),
            zoom: false,
            offsets: [egui::Vec2::ZERO; 2],
            sync_to: [None, None],
            made_with: self.o.clone(),
        };
        Self::run_preview(ctx, &mut pv, &self.o);
        self.preview = Some(pv);
    }

    fn run_preview(ctx: &egui::Context, pv: &mut PreviewView, o: &ArchiveOptions) {
        let (tx, rx) = channel();
        let (item, o2, c) = (pv.item.clone(), o.clone(), ctx.clone());
        std::thread::spawn(move || {
            winutil::background_thread();
            let _ = tx.send(archive::preview(&item, &o2));
            c.request_repaint();
        });
        pv.rx = Some(rx);
        pv.result = None;
        pv.tex = None;
        pv.error.clear();
        pv.made_with = o.clone();
    }

    fn save(&self) {
        let mut s = Settings::load();
        s.archive = self.o.clone();
        let _ = s.save();
    }

    /// Returns Done(options) when closed.
    pub fn show(&mut self, ctx: &egui::Context, hwnd: Hwnd, a: &Archive) -> Outcome<ArchiveOptions> {
        if let Some(rx) = &self.enc_rx {
            if let Ok((v, vmaf)) = rx.try_recv() {
                self.encoders = Some(v);
                self.vmaf = vmaf;
                self.enc_rx = None;
            }
        }
        let free = ctx.memory(|m| m.focused().is_none());
        self.keys = if free {
            ctx.input_mut(|i| {
                use egui::{Key, Modifiers as M};
                Keys {
                    enter: i.consume_key(M::NONE, Key::Enter),
                    space: i.consume_key(M::NONE, Key::Space),
                    left: i.consume_key(M::NONE, Key::ArrowLeft),
                    right: i.consume_key(M::NONE, Key::ArrowRight),
                    k: i.consume_key(M::NONE, Key::K),
                }
            })
        } else {
            Keys::default()
        };
        if let Some(dir) = self.pending_scan.take() {
            let now = a.snapshot();
            if now.busy() || self.dupes.snapshot().busy() {
                self.message = "Wait for the current scan or run to finish, then drop the folder again.".into();
            } else {
                a.reset();
                self.dupes.reset();
                self.history = None;
                self.preview = None;
                let mut o = self.o.clone();
                o.folders = vec![dir.to_string_lossy().into_owned()];
                self.message.clear();
                self.once = Some(dir);
                a.scan(o, false, false);
            }
        }
        let st = a.snapshot();
        if st.phase == Phase::Idle {
            self.once = None;
        }
        self.last_state = (st.phase == Phase::Ready).then(|| st.clone());
        if st.phase == Phase::Ready {
            if let Some(act) = self.auto_preview.take() {
                self.open_preview(ctx, &st, act, 0);
            }
        }
        let ds = self.dupes.snapshot();
        let mut close = false;
        let screen = ctx.content_rect();
        Modal::new(Id::unique("archive")).show(ctx, |ui| {
            // fit small windows: never wider than the window, scroll when taller
            ui.set_width((screen.width() - 70.0).clamp(560.0, 1000.0));
            ui.horizontal(|ui| {
                ui.label(bold("Archive compression", 20.0));
                if st.auto && st.busy() {
                    ui.label(RichText::new("  running by itself").color(pal(ui).muted));
                }
            });
            let h = (screen.height() - 150.0).max(260.0);
            egui::ScrollArea::vertical().id_salt("archive-body").max_height(h).min_scrolled_height(h).auto_shrink([false, true]).show(ui, |ui| {
                ui.set_width(ui.available_width() - 6.0);
                match st.phase {
                    Phase::Idle if ds.phase != DupPhase::Idle => self.duplicates(ui, hwnd, &ds),
                    Phase::Idle if self.history.is_some() => self.history_screen(ui, hwnd),
                    Phase::Ready if self.preview.is_some() => self.preview_screen(ui),
                    Phase::Idle => self.setup(ui, hwnd, a, &mut close),
                    Phase::Scanning => self.scanning(ui, a, &st),
                    Phase::Ready => self.ready(ui, a, &st),
                    Phase::Running | Phase::Paused => self.running(ui, a, &st, &mut close),
                    Phase::Done => self.done(ui, hwnd, a, &st),
                }
            });
        });
        if st.busy() || ds.busy() || self.preview.as_ref().is_some_and(|p| p.rx.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if st.phase != Phase::Ready && self.preview.take().is_some() {
            archive::clear_previews();
        }
        if close {
            archive::clear_previews();
            self.save();
            return Outcome::Done(self.o.clone());
        }
        Outcome::Open
    }

    // ------------------------------------------------------------------ setup

    fn encoder_text(&self) -> String {
        let Some(list) = &self.encoders else { return "Checking your graphics card…".into() };
        if list.is_empty() {
            return if media::find_ffmpeg().is_none() {
                "Videos and audio need FFmpeg: convert one video in the main window once to download it.".into()
            } else {
                "Your FFmpeg has no AV1 or H.265 encoder, so videos will be skipped.".into()
            };
        }
        let gpu = list.iter().find(|e| e.gpu && e.av1);
        let cpu = list.iter().find(|e| !e.gpu && e.av1);
        match (self.o.video_encoder.as_str(), gpu, cpu) {
            ("cpu", _, Some(c)) => format!("Uses your {}.", c.label),
            (_, Some(g), _) if g.name.ends_with("_nvenc") => format!("Uses your {}, two videos at a time: fast, and the processor stays free.", g.label),
            (_, Some(g), _) => format!("Uses your {}: fast, and the processor stays free.", g.label),
            (_, None, Some(c)) => format!("No graphics card that can encode AV1 was found, so it uses your {} (slower).", c.label),
            _ => format!("No AV1 encoder found; uses {} instead.", list[0].label),
        }
    }

    fn setup(&mut self, ui: &mut Ui, hwnd: Hwnd, a: &Archive, close: &mut bool) {
        muted(ui, "Shrinks the pictures, videos, recordings and PDFs in folders you keep. Each file is replaced only after the smaller version has been checked, and the original goes to the Recycle Bin.");
        ui.add_space(4.0);
        let mut changed = false;
        ui.columns(2, |cols| {
            let (l, r) = cols.split_at_mut(1);
            let ui = &mut l[0];
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Folders");
                if self.o.folders.is_empty() {
                    hint(ui, "Add the folders you use as an archive. Subfolders are included.");
                }
                let mut remove = None;
                for (i, f) in self.o.folders.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let ok = Path::new(f).is_dir();
                        ui.add(egui::Label::new(RichText::new(format!("📁  {f}")).color(if ok { pal(ui).text } else { pal(ui).danger })).truncate())
                            .on_hover_text(if ok { f.clone() } else { format!("{f}\n(not found)") });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "✕").on_hover_text("Remove from the list (nothing is deleted)").clicked() {
                                remove = Some(i);
                            }
                        });
                    });
                }
                if let Some(i) = remove {
                    self.o.folders.remove(i);
                    changed = true;
                }
                if ui.button("+  Add folder…").clicked() {
                    if let Some(d) = hwnd.folder("Add an archive folder") {
                        let d = d.to_string_lossy().into_owned();
                        if !self.o.folders.iter().any(|f| f.eq_ignore_ascii_case(&d)) {
                            self.o.folders.push(d);
                            changed = true;
                        }
                    }
                }
                section(ui, "What to compress");
                changed |= ui.checkbox(&mut self.o.videos, "Videos → AV1").on_hover_text("H.264, MPEG-2, WMV, Motion JPEG and other older formats. Videos that are already H.265, AV1 or VP9 are left alone. Sound and subtitles are copied unchanged.").changed();
                let becomes = Action::Photo.becomes(&self.o);
                changed |= ui.checkbox(&mut self.o.photos, format!("Photos (JPG) → {becomes}")).on_hover_text("Keeps the date, camera and location details. Motion photos and HDR photos are left alone.").changed();
                if self.o.photos {
                    ui.horizontal(|ui| {
                        ui.add_space(26.0);
                        ui.vertical(|ui| {
                            changed |= chips(ui, &[("avif", "AVIF"), ("jxl", "JPEG XL"), ("jxl_lossless", "JPEG XL lossless")], &mut self.o.photo_format, 3);
                            hint(ui, match self.o.photo_format.as_str() {
                                "jxl_lossless" => "The exact same photo, byte for byte, about 20% smaller. It can be turned back into the original JPEG at any time. Ratings and keywords are kept.",
                                "jxl" => "Very small and several times faster to make than AVIF, with the colour profile kept. Opens in Windows 11 with Microsoft's free “JPEG XL Image Extension”, in Photoshop, Lightroom and most photo apps.",
                                _ => "Smallest files that open almost everywhere (Windows, phones, browsers). Photos with ratings/keywords or wide-colour profiles are left alone.",
                            });
                        });
                    });
                }
                changed |= ui
                    .checkbox(&mut self.o.heic_to_jxl, "iPhone photos (HEIC) → JPEG XL")
                    .on_hover_text("So they open on any PC without Microsoft's paid HEVC extension. Keeps the date, camera, location and the wide (Display P3) colours. Only replaced when the JPEG XL isn't bigger. HDR photos and portraits with depth maps are left alone: on recent iPhones that's most photos.")
                    .changed();
                if (self.o.photos && self.o.photo_format != "jxl_lossless") || self.o.heic_to_jxl {
                    ui.horizontal(|ui| {
                        ui.add_space(26.0);
                        ui.spacing_mut().slider_width = 160.0;
                        muted(ui, "Quality");
                        changed |= ui.add(egui::Slider::new(&mut self.o.photo_quality, 50..=95).show_value(false)).changed();
                        let q = self.o.photo_quality;
                        muted(ui, &format!("{q}{}", if q == 80 { "  (recommended)" } else if q >= 88 { "  (bigger files)" } else if q < 70 { "  (visible loss)" } else { "" }));
                    });
                }
                changed |= ui.checkbox(&mut self.o.graphics, "Screenshots & graphics (PNG, BMP, TIFF) → lossless WebP").on_hover_text("Pixel-perfect: every file is checked to be identical to the original.").changed();
                let audio_label = if self.o.audio_format == "opus" { "Lossless audio (WAV, AIFF, FLAC, ALAC) → Opus" } else { "WAV / AIFF recordings → FLAC (lossless)" };
                changed |= ui.checkbox(&mut self.o.audio, audio_label).on_hover_text("MP3, AAC and other already-compressed audio is left alone.").changed();
                if self.o.audio {
                    ui.horizontal(|ui| {
                        ui.add_space(26.0);
                        ui.vertical(|ui| {
                            changed |= chips(ui, &[("flac", "FLAC (identical)"), ("opus", "Opus (listening copies)")], &mut self.o.audio_format, 2);
                            hint(ui, if self.o.audio_format == "opus" {
                                "About 10× smaller than FLAC at 160 kbit/s, which sounds the same as the original for almost everyone. Tags and cover art are kept. Not for masters you might edit again."
                            } else {
                                "Identical sound at about half the size of WAV."
                            });
                        });
                    });
                }
                changed |= ui
                    .checkbox(&mut self.o.pdfs, "PDFs → compressed")
                    .on_hover_text("Re-compresses big pictures inside PDFs (scans). Black-and-white scanned pages become 1-bit images (the way scanners and fax machines store them): much smaller, and the text stays sharp.")
                    .changed();
                changed |= ui
                    .checkbox(&mut self.o.zips, "Photos inside ZIP files")
                    .on_hover_text("Rebuilds each ZIP with the photos and screenshots inside it compressed like loose files. Everything else is copied across unchanged, and the new ZIP is read back in full before it replaces the old one. Password-protected ZIPs are left alone.\n\nRAR and 7z files can't be done: no free tool can write RAR, and rebuilding 7z means unpacking everything.")
                    .changed();
            });
            let ui = &mut r[0];
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Video quality");
                changed |= chips(ui, &[("best", "Best"), ("high", "High (recommended)"), ("small", "Smaller")], &mut self.o.video_quality, 3);
                hint(ui, match self.o.video_quality.as_str() {
                    "best" => "Visually identical, even paused. Files are about twice the size of High.",
                    "small" => "Smallest files. Fine detail softens a little; good for clips you rarely watch.",
                    _ => "Looks the same as the original in normal viewing, typically 50-80% smaller than H.264.",
                });
                changed |= ui
                    .checkbox(&mut self.o.screen_mode, "Spot screen recordings")
                    .on_hover_text("Recordings from the Snipping Tool, Game Bar, OBS, ShadowPlay, ShareX and similar (judged by name, folder and the recorder's tags) get settings made for text and still screens: typically 3-6 times smaller than normal video settings, with text staying sharp.")
                    .changed();
                changed |= ui.checkbox(&mut self.o.quality_check, "Check each video's quality and redo it if needed").on_hover_text("Measures every new video against the original with VMAF (the score streaming services use; 100 = identical). If it falls short, it's encoded again at higher quality, up to twice. Adds a few seconds per video.").changed();
                if self.o.quality_check {
                    let target = match self.o.video_quality.as_str() {
                        "best" => 95,
                        "small" => 90,
                        _ => 93,
                    };
                    if self.encoders.is_some() && !self.vmaf && media::find_ffmpeg().is_some() {
                        hint(ui, "Your copy of FFmpeg can't measure quality (it has no VMAF), so this is skipped.");
                    } else {
                        hint(ui, &format!("Target: VMAF {target} or more (95+ can't be told apart from the original)."));
                    }
                }
                section(ui, "Encode videos on");
                changed |= chips(ui, &[("gpu", "Graphics card (fastest)"), ("cpu", "Processor (smaller, slower)")], &mut self.o.video_encoder, 2);
                hint(ui, &self.encoder_text());
                section(ui, "Only replace a file if");
                ui.horizontal(|ui| {
                    muted(ui, "the new one is at least");
                    let items: Vec<(i64, String)> = [5, 10, 20, 30].iter().map(|v| (*v, format!("{v}%{}", if *v == 10 { " (recommended)" } else { "" }))).collect();
                    changed |= combo(ui, "minsave", &mut self.o.min_saving, &items, 150.0);
                    muted(ui, "smaller");
                });
            });
            ui.add_space(8.0);
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                section(ui, "Automatic");
                ui.horizontal(|ui| {
                    changed |= ui.checkbox(&mut self.o.auto, "Run by itself when the PC has been idle for").changed();
                    let items: Vec<(i64, String)> = [5, 10, 20, 30, 60].iter().map(|m| (*m, format!("{m} min"))).collect();
                    changed |= combo(ui, "idlemin", &mut self.o.idle_minutes, &items, 80.0);
                });
                ui.add_enabled_ui(self.o.auto, |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(&mut self.o.window, "Only between").changed();
                        let hours: Vec<(i64, String)> = (0..24).map(|h| (h, format!("{h:02}:00"))).collect();
                        changed |= combo(ui, "fromh", &mut self.o.from_hour, &hours, 70.0);
                        ui.label("and");
                        changed |= combo(ui, "toh", &mut self.o.to_hour, &hours, 70.0);
                    });
                    hint(ui, "It pauses the moment you use the PC or start a game, and carries on when you're away again. Only new files are looked at after the first run.");
                    if self.o.auto && !self.startup && ui.checkbox(&mut self.startup, "Start File Converter with Windows (needed for this)").changed() {
                        let _ = winutil::set_startup(Some(&winutil::command_line("--background")));
                        let mut s = Settings::load();
                        s.watch.start_with_windows = true;
                        let _ = s.save();
                    }
                });
            });
        });
        if changed {
            self.save();
        }
        if !self.message.is_empty() {
            ui.add_space(4.0);
            info_box(ui, &self.message);
        }
        ui.add_space(2.0);
        hint(ui, "Tip: drop a folder on this window to scan it once without adding it to the list. Enter scans.");
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if let Some((n, when, dup)) = archive::undo_summary() {
                let (tip, question) = if dup {
                    (format!("{when}: put back the {n} duplicate{} that were moved out", plural(n)), format!("Put back the {n} duplicate{} removed on {when}?", plural(n)))
                } else {
                    (
                        format!("{when}: put back {n} original{} and move the compressed files to the Recycle Bin", plural(n)),
                        format!("Put back the {n} original{} from the last run ({when}) and move the compressed versions to the Recycle Bin?", plural(n)),
                    )
                };
                if ui.button("↶  Undo last run").on_hover_text(tip).clicked() && hwnd.ask(&question) {
                    let (restored, problems) = archive::undo_last();
                    self.message = format!("Put back {restored} file{}.{}", plural(restored), if problems.is_empty() { String::new() } else { format!("  {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) });
                }
            }
            let roots: Vec<std::path::PathBuf> = self.o.folders.iter().map(std::path::PathBuf::from).filter(|p| p.is_dir()).collect();
            if ui
                .add_enabled(!roots.is_empty(), egui::Button::new("⧉  Duplicates…"))
                .on_hover_text("Finds files with exactly the same contents in these folders (whatever their names) so you can move the extra copies to the Recycle Bin.")
                .clicked()
            {
                self.find_duplicates(false);
            }
            if ui
                .add_enabled(!roots.is_empty(), egui::Button::new("▦  Similar photos…"))
                .on_hover_text("Finds burst shots and resized or re-saved copies of the same photo, so you can keep the best one.")
                .clicked()
            {
                self.find_duplicates(true);
            }
            if ui.button("🕘  History").on_hover_text("Every run, the space it saved, and undo for any of them").clicked() {
                self.message.clear();
                self.history = Some(archive::history());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let any = self.o.videos || self.o.photos || self.o.graphics || self.o.audio || self.o.pdfs || self.o.heic_to_jxl || self.o.zips;
                let ready = !self.o.folders.is_empty() && any;
                if primary(ui, "Scan folders", ready).on_hover_text("Looks through the folders first. Nothing changes until you press Start. (Enter)").clicked() || (ready && self.keys.enter) {
                    self.message.clear();
                    self.save();
                    a.scan(self.o.clone(), false, false);
                }
                if ui.button("Close").clicked() {
                    *close = true;
                }
            });
        });
    }

    // ------------------------------------------------------------------ scanning

    fn scanning(&mut self, ui: &mut Ui, a: &Archive, st: &State) {
        ui.add_space(30.0);
        ui.vertical_centered(|ui| {
            ui.label(bold("Looking through your folders…", 17.0));
            ui.add_space(6.0);
            let text = if st.scan_probed > 0 {
                format!("{} files found · checked {} videos and recordings", count(st.scan_seen), count(st.scan_probed))
            } else {
                format!("{} files found", count(st.scan_seen))
            };
            muted(ui, &text);
            if !st.scan_note.is_empty() {
                muted(ui, &st.scan_note);
            }
            ui.add_space(8.0);
            ui.add(egui::ProgressBar::new(0.0).animate(true).desired_width(420.0).desired_height(8.0));
            ui.add_space(10.0);
            if ui.button("Stop").clicked() {
                a.stop();
            }
        });
        ui.add_space(30.0);
    }

    // ------------------------------------------------------------------ scan results

    fn ready(&mut self, ui: &mut Ui, a: &Archive, st: &State) {
        let Some(scan) = &st.scan else { return };
        let p = pal(ui);
        let (tin, tout) = (scan.total_in(), scan.total_out());
        ui.add_space(4.0);
        if let Some(dir) = &self.once {
            muted(ui, &format!("One-time scan of “{}” (not added to your folders)", dir.display()));
        }
        if scan.items.is_empty() {
            info_box(ui, &if scan.remembered > 0 {
                format!("Nothing new to compress. {} file{} were already done or checked before.", count(scan.remembered), plural(scan.remembered))
            } else {
                "Nothing here can be made noticeably smaller.".to_string()
            });
        } else {
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(bold(format!("Can save about {}", human_size(tin.saturating_sub(tout) as f64)), 24.0).color(p.success));
                    ui.add_space(10.0);
                    muted(ui, &format!(
                        "{} files · {} now · about {} of work",
                        count(scan.items.len()),
                        human_size(tin as f64),
                        archive::duration_text(scan.est_secs)
                    ))
                    .on_hover_text(if scan.learned { "Estimates are adjusted from what your earlier runs actually achieved." } else { "Estimates get more accurate after a few runs: each run's real results are remembered." });
                });
                ui.add_space(4.0);
                let mut want_preview = None;
                egui::Grid::new("plan").num_columns(6).spacing([28.0, 6.0]).show(ui, |ui| {
                    for h in ["", "Files", "Size now", "After (estimate)", "Becomes", ""] {
                        ui.label(RichText::new(h).color(p.muted).strong());
                    }
                    ui.end_row();
                    for act in Action::ALL {
                        let items: Vec<&archive::Item> = scan.items.iter().filter(|i| i.action == act).collect();
                        if items.is_empty() {
                            continue;
                        }
                        let b: u64 = items.iter().map(|i| i.size).sum();
                        let c: u64 = items.iter().map(|i| i.est_out).sum();
                        ui.label(act.label());
                        ui.label(count(items.len()));
                        ui.label(human_size(b as f64));
                        ui.label(format!("~{}  (−{}%)", human_size(c as f64), pct(c, b)));
                        ui.label(RichText::new(act.becomes(&scan.opts)).color(p.muted));
                        if matches!(act, Action::Video | Action::Photo | Action::Heic | Action::Graphic) {
                            if ghost(ui, "👁  Preview").on_hover_text("Compress one of these with the current settings and compare it with the original. Nothing is changed.").clicked() {
                                want_preview = Some(act);
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
                if let Some(act) = want_preview {
                    self.open_preview(ui.ctx(), st, act, 0);
                }
                if scan.items.iter().any(|i| i.action == Action::Video) && !scan.encoder.is_empty() {
                    ui.add_space(4.0);
                    let lanes = if scan.lanes > 1 { format!(", {} at a time", scan.lanes) } else { String::new() };
                    let check = if scan.quality_check { " Each one is quality-checked (VMAF) and redone at higher quality if it falls short." } else { "" };
                    muted(ui, &format!("Videos are encoded on your {}{lanes}.{check}", scan.encoder));
                }
                let screens = scan.items.iter().filter(|i| i.video.as_ref().is_some_and(|v| v.screen)).count();
                if screens > 0 {
                    muted(ui, &format!("{} screen recording{} found: encoded with settings for sharp text at a much smaller size.", count(screens), plural(screens)));
                }
                if scan.learned {
                    muted(ui, "Estimates adjusted from your earlier runs.");
                }
                if (scan.opts.photo_format == "jxl" && scan.items.iter().any(|i| i.action == Action::Photo)) || scan.items.iter().any(|i| i.action == Action::Heic) {
                    muted(ui, "JPEG XL photos open in Windows 11 with Microsoft's free “JPEG XL Image Extension” (Microsoft Store).");
                }
            });
        }
        if !scan.space.is_empty() {
            ui.add_space(6.0);
            space_chart(ui, scan);
        }
        ui.add_space(6.0);
        let mut extra = vec![];
        if scan.remembered > 0 {
            extra.push(format!("{} already done or checked on an earlier run", count(scan.remembered)));
        }
        if !scan.kept.is_empty() {
            extra.push(format!("{} left alone", count(scan.kept.len())));
        }
        if !extra.is_empty() {
            egui::CollapsingHeader::new(format!("Not included: {}", extra.join(" · "))).id_salt("notincl").show(ui, |ui| {
                notes_list(ui, &scan.kept, "kept-scan");
            });
        }
        ui.add_space(4.0);
        hint(ui, "Originals go to the Recycle Bin (drives without one: a “_Originals (File Converter)” folder). You can close this window while it works; it carries on in the tray.");
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("← Back").clicked() {
                a.reset();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !scan.items.is_empty() && (primary(ui, "Start compressing", true).on_hover_text("Enter").clicked() || self.keys.enter) {
                    a.start(self.o.clone());
                }
            });
        });
    }

    // ------------------------------------------------------------------ running

    fn running(&mut self, ui: &mut Ui, a: &Archive, st: &State, close: &mut bool) {
        let p = pal(ui);
        let paused = st.phase == Phase::Paused;
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(bold(format!("Saved {} so far", human_size(st.saved() as f64)), 22.0).color(p.success));
                ui.add_space(10.0);
                let left = st.remaining().map(|s| format!(" · about {} left", archive::duration_text(s))).unwrap_or_default();
                muted(ui, &format!("{} of {} files{}", count(st.done), count(st.total), if paused { String::new() } else { left }));
            });
            let f = if st.est_total > 0.0 { (st.est_done / st.est_total) as f32 } else { 0.0 };
            let f = f.max(if st.total > 0 { st.done as f32 / st.total as f32 * 0.98 } else { 0.0 }).min(1.0);
            ui.add(egui::ProgressBar::new(f).desired_height(10.0).fill(if paused { p.muted } else { p.accent }));
            if paused {
                ui.label(RichText::new(if st.auto_paused { "Paused while you use the PC. It carries on when you're away." } else { "Paused." }).color(p.muted));
            }
            ui.add_space(4.0);
            for (path, prog) in st.current.iter().take(6) {
                ui.horizontal(|ui| {
                    // pictures report no progress of their own: show that they're working
                    ui.add(egui::ProgressBar::new(*prog).desired_width(120.0).desired_height(6.0).fill(p.accent).animate(*prog <= 0.0 && !paused));
                    let name = if *prog >= 0.999 { format!("{}   · checking quality", file_name(path)) } else { file_name(path) };
                    ui.add(egui::Label::new(RichText::new(name).color(p.text)).truncate()).on_hover_text(path.display().to_string());
                });
            }
            if !st.failed.is_empty() || !st.kept.is_empty() {
                ui.add_space(4.0);
                muted(ui, &format!("{} kept as they were (not worth it) · {} couldn't be done", count(st.kept.len()), count(st.failed.len())));
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button(if paused { "▶  Resume" } else { "⏸  Pause" }).on_hover_text("Space").clicked() || self.keys.space {
                if paused {
                    a.resume();
                } else {
                    a.pause(false);
                }
            }
            if ui.button("Stop").on_hover_text("Stops after putting back the file it's working on. Finished files stay compressed.").clicked() {
                a.stop();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close (keeps going)").clicked() {
                    *close = true;
                }
            });
        });
    }

    // ------------------------------------------------------------------ report

    fn done(&mut self, ui: &mut Ui, hwnd: Hwnd, a: &Archive, st: &State) {
        let p = pal(ui);
        let before: u64 = st.replaced.iter().map(|r| r.before).sum();
        let after: u64 = st.replaced.iter().map(|r| r.after).sum();
        ui.add_space(4.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let head = if st.replaced.is_empty() { "Nothing needed replacing".to_string() } else { format!("Saved {}", human_size(st.saved() as f64)) };
                ui.label(bold(head, 24.0).color(if st.replaced.is_empty() { p.text } else { p.success }));
                ui.add_space(10.0);
                if !st.replaced.is_empty() {
                    muted(ui, &format!(
                        "{} file{}: {} → {} (−{}%) · took {}{}",
                        count(st.replaced.len()),
                        plural(st.replaced.len()),
                        human_size(before as f64),
                        human_size(after as f64),
                        pct(after, before),
                        archive::duration_text(st.active().as_secs_f64()),
                        if st.stopped { " · stopped early" } else { "" }
                    ));
                }
            });
            let rows = archive::by_action(st);
            let scan_opts = st.scan.as_ref().map(|s| s.opts.clone()).unwrap_or_default();
            if !rows.is_empty() {
                egui::Grid::new("done-by-type").num_columns(4).spacing([28.0, 6.0]).show(ui, |ui| {
                    for (act, n, b, c) in rows {
                        ui.label(act.label());
                        ui.label(count(n));
                        ui.label(format!("{} → {}", human_size(b as f64), human_size(c as f64)));
                        ui.label(RichText::new(format!("−{}%, now {}", pct(c, b), act.becomes(&scan_opts))).color(p.muted));
                        ui.end_row();
                    }
                });
            }
            let est: u64 = st.replaced.iter().map(|r| r.before.saturating_sub(r.est_out)).sum();
            if est > 0 && !st.replaced.is_empty() {
                let real = before.saturating_sub(after);
                let off = (real as f64 / est as f64 - 1.0) * 100.0;
                let how = if off.abs() < 5.0 { "right on".to_string() } else if off > 0.0 { format!("{off:.0}% more") } else { format!("{:.0}% less", -off) };
                muted(ui, &format!("Estimated to save {}, actually saved {} ({how}). The next scan's estimates learn from this.", human_size(est as f64), human_size(real as f64)));
            }
            let checked: Vec<archive::Check> = st.replaced.iter().filter_map(|r| r.check).collect();
            if !checked.is_empty() {
                let avg = checked.iter().map(|c| c.vmaf).sum::<f64>() / checked.len() as f64;
                let low = checked.iter().map(|c| c.vmaf).fold(f64::MAX, f64::min);
                let redone = checked.iter().filter(|c| c.redos > 0).count();
                ui.add_space(2.0);
                muted(ui, &format!(
                    "Video quality (VMAF, 100 = identical): average {avg:.1}, lowest {low:.1}{}",
                    if redone > 0 { format!(" · {redone} redone at higher quality to reach the target") } else { String::new() }
                ));
            }
            let folders = archive::by_folder(st);
            if folders.len() > 1 {
                ui.add_space(4.0);
                section(ui, "Saved by folder");
                let roots: Vec<std::path::PathBuf> = st.scan.as_ref().map(|s| s.roots.clone()).unwrap_or_default();
                for (f, b) in folders.iter().take(5) {
                    // "Archive\Videos" rather than the whole path
                    let short = roots
                        .iter()
                        .find_map(|r| f.strip_prefix(r).ok().map(|rel| Path::new(&file_name(r)).join(rel)))
                        .unwrap_or_else(|| f.clone());
                    ui.horizontal(|ui| {
                        ui.add_sized([90.0, 20.0], egui::Label::new(RichText::new(human_size(*b as f64)).strong()));
                        ui.add(egui::Label::new(short.display().to_string()).truncate()).on_hover_text(f.display().to_string());
                    });
                }
            }
        });
        let binned: u64 = st.replaced.iter().filter(|r| r.bin).map(|r| r.before).sum();
        let aside = st.replaced.iter().filter(|r| !r.bin).count();
        if binned > 0 {
            ui.add_space(4.0);
            info_box(ui, &format!("The originals ({}) are in the Recycle Bin. Empty it when you're happy to get the space back.", human_size(binned as f64)));
        }
        if aside > 0 {
            ui.add_space(4.0);
            info_box(ui, &format!("{aside} original{} went to “{ORIGINALS_DIR}” folders inside your archive (that drive has no Recycle Bin). Delete those folders when you're happy.", plural(aside)));
        }
        let mut kept = st.kept.clone();
        if let Some(scan) = &st.scan {
            kept.extend(scan.kept.iter().cloned());
        }
        if !st.failed.is_empty() {
            egui::CollapsingHeader::new(RichText::new(format!("{} couldn't be done (tried again next time)", count(st.failed.len()))).color(p.danger)).id_salt("failed").show(ui, |ui| {
                notes_list(ui, &st.failed, "failed-list");
            });
        }
        if !kept.is_empty() {
            egui::CollapsingHeader::new(format!("{} left as they were", count(kept.len()))).id_salt("kept").show(ui, |ui| {
                notes_list(ui, &kept, "kept-list");
            });
        }
        if !self.message.is_empty() {
            info_box(ui, &self.message);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if let Some(r) = &st.report {
                if ui.button("Open full report").clicked() {
                    winutil::open_path(r);
                }
            }
            if binned > 0 && ui.button("Open Recycle Bin").clicked() {
                let _ = std::process::Command::new("explorer").arg("shell:RecycleBinFolder").spawn();
            }
            if !st.replaced.is_empty()
                && ui.button("↶  Undo this run").clicked()
                && hwnd.ask(&format!("Put back the {} original{} and move the compressed versions to the Recycle Bin?", st.replaced.len(), plural(st.replaced.len())))
            {
                let (restored, problems) = archive::undo_last();
                a.reset();
                self.message = format!("Put back {restored} original{}.{}", plural(restored), if problems.is_empty() { String::new() } else { format!("  {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary(ui, "Done", true).on_hover_text("Enter").clicked() || self.keys.enter {
                    a.reset();
                }
            });
        });
    }
}

impl ArchiveDialog {
    // ------------------------------------------------------------------ duplicates

    fn duplicates(&mut self, ui: &mut Ui, hwnd: Hwnd, ds: &DupState) {
        let p = pal(ui);
        let roots: Vec<std::path::PathBuf> = self.o.folders.iter().map(std::path::PathBuf::from).collect();
        let short = |path: &Path| -> String {
            roots
                .iter()
                .find_map(|r| path.strip_prefix(r).ok().map(|rel| Path::new(&file_name(r)).join(rel)))
                .unwrap_or_else(|| path.to_path_buf())
                .display()
                .to_string()
        };
        let what = if ds.similar { "similar photos" } else { "identical files" };
        match ds.phase {
            DupPhase::Scanning | DupPhase::Removing => {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    if ds.phase == DupPhase::Removing {
                        ui.label(bold("Moving the extra copies…", 17.0));
                        ui.add_space(6.0);
                        muted(ui, &format!("{} of {} done", count(ds.removed), count(ds.extra_files())));
                    } else {
                        ui.label(bold(format!("Looking for {what}…"), 17.0));
                        ui.add_space(6.0);
                        let t = if ds.similar && ds.to_hash > 0 {
                            format!("{} files looked at · comparing photos: {} of {}", count(ds.files_seen), count(ds.hashed as usize), count(ds.to_hash as usize))
                        } else if ds.to_hash > 0 {
                            format!("{} files looked at · comparing contents: {} of {}", count(ds.files_seen), human_size(ds.hashed as f64), human_size(ds.to_hash as f64))
                        } else {
                            format!("{} files looked at", count(ds.files_seen))
                        };
                        muted(ui, &t);
                    }
                    ui.add_space(8.0);
                    let f = if ds.to_hash > 0 && ds.phase == DupPhase::Scanning { (ds.hashed as f32 / ds.to_hash as f32).min(1.0) } else { 0.0 };
                    ui.add(egui::ProgressBar::new(f).animate(f == 0.0).desired_width(420.0).desired_height(8.0));
                    ui.add_space(10.0);
                    if ui.button("Stop").clicked() {
                        self.dupes.stop();
                    }
                });
                ui.add_space(30.0);
            }
            DupPhase::Ready => {
                ui.add_space(4.0);
                if ds.groups.is_empty() {
                    info_box(ui, &if ds.similar {
                        "No similar photos found.".to_string()
                    } else {
                        format!("No duplicates: every file over {} in these folders is one of a kind.", human_size(crate::dupes::MIN_SIZE as f64))
                    });
                } else {
                    card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let head = if ds.similar { format!("{} to free", human_size(ds.extra_bytes() as f64)) } else { format!("{} in extra copies", human_size(ds.extra_bytes() as f64)) };
                            ui.label(bold(head, 24.0).color(p.success));
                            ui.add_space(10.0);
                            let t = if ds.similar {
                                format!("{} group{} of similar photos · {} to move out", count(ds.groups.len()), plural(ds.groups.len()), count(ds.extra_files()))
                            } else {
                                format!("{} file{} with an identical twin · {} to move out", count(ds.groups.len()), plural(ds.groups.len()), count(ds.extra_files()))
                            };
                            muted(ui, &t);
                        });
                        hint(ui, if ds.similar {
                            "These are different files that show (nearly) the same picture: burst shots, resized or re-saved copies. The best of each group is ticked to keep (most pixels, then sharpest). Tick any others you want to keep too; the rest go to the Recycle Bin."
                        } else {
                            "Contents compared byte for byte, whatever the names. Pick the copy to keep in each group; by default it's the oldest one with the shortest name."
                        });
                    });
                    ui.add_space(6.0);
                    let shown = ds.groups.len().min(300);
                    let mut keep = None;
                    let mut toggle = None;
                    for (gi, g) in ds.groups.iter().take(shown).enumerate() {
                        card(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if ds.similar {
                                ui.label(RichText::new(format!("{} photos · {} to free", g.files.len(), human_size(g.extra_bytes() as f64))).strong());
                                ui.horizontal_wrapped(|ui| {
                                    for (fi, f) in g.files.iter().enumerate() {
                                        ui.vertical(|ui| {
                                            ui.set_width(170.0);
                                            let tex = f.photo.as_ref().and_then(|ph| ph.thumb.as_ref()).map(|t| {
                                                self.thumbs.entry(f.path.clone()).or_insert_with(|| texture(ui.ctx(), &format!("thumb-{}", f.path.display()), t)).clone()
                                            });
                                            let kept = g.keep[fi];
                                            match tex {
                                                Some(t) => {
                                                    let sz = t.size_vec2();
                                                    let s = (166.0 / sz.x).min(124.0 / sz.y);
                                                    let img = egui::Image::new((t.id(), sz * s)).tint(if kept { egui::Color32::WHITE } else { egui::Color32::from_white_alpha(110) });
                                                    let r = ui.add(img.sense(egui::Sense::click()));
                                                    if r.clicked() || (r.hovered() && self.keys.k) {
                                                        toggle = Some((gi, fi));
                                                    }
                                                    if r.double_clicked() {
                                                        winutil::open_path(&f.path);
                                                    }
                                                    r.on_hover_text(format!("{}\nClick (or K) to keep or not · double-click to open", f.path.display()));
                                                }
                                                None => {
                                                    ui.add_sized([166.0, 124.0], egui::Label::new(RichText::new("no preview").color(p.muted)));
                                                }
                                            }
                                            let mut k = kept;
                                            if ui.checkbox(&mut k, if fi == g.best() && kept { "Keep (best)" } else { "Keep" }).changed() {
                                                toggle = Some((gi, fi));
                                            }
                                            let info = f.photo.as_ref().map(|ph| format!("{}×{} · {}", ph.width, ph.height, human_size(f.size as f64))).unwrap_or_else(|| human_size(f.size as f64));
                                            ui.add(egui::Label::new(RichText::new(file_name(&f.path)).size(12.0)).truncate());
                                            ui.label(RichText::new(info).color(p.muted).size(11.5));
                                        });
                                    }
                                });
                            } else {
                                ui.label(RichText::new(format!("{} × {}  ·  {} extra", human_size(g.size as f64), g.files.len(), human_size(g.extra_bytes() as f64))).strong());
                                for (fi, f) in g.files.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        let date = chrono::DateTime::from_timestamp(f.mtime, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
                                        let kept = g.keep[fi];
                                        let label = RichText::new(short(&f.path)).color(if kept { p.text } else { p.muted });
                                        if ui.radio(kept, label).on_hover_text(format!("{}\nModified {date}", f.path.display())).clicked() {
                                            keep = Some((gi, fi));
                                        }
                                        ui.label(RichText::new(if kept { format!("keep · {date}") } else { date }).color(p.muted).size(12.0));
                                    });
                                }
                            }
                        });
                        ui.add_space(4.0);
                    }
                    if let Some((g, f)) = keep {
                        self.dupes.set_keep(g, f);
                    }
                    if let Some((g, f)) = toggle {
                        self.dupes.toggle_keep(g, f);
                    }
                    if ds.groups.len() > shown {
                        muted(ui, &format!("…and {} more groups (the best one is kept in each)", count(ds.groups.len() - shown)));
                    }
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("← Back").clicked() {
                        self.dupes.reset();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let n = ds.extra_files();
                        let things = |n: usize| if ds.similar { format!("{} photo{}", count(n), plural(n)) } else { format!("{} extra cop{}", count(n), if n == 1 { "y" } else { "ies" }) };
                        if n > 0
                            && (primary(ui, &format!("Move {} to the Recycle Bin", things(n)), true).on_hover_text("Enter").clicked() || self.keys.enter)
                            && hwnd.ask(&format!(
                                "Move {} ({}) to the Recycle Bin? {} “Undo” in History brings them back.",
                                things(n),
                                human_size(ds.extra_bytes() as f64),
                                if ds.similar { "The ticked photos stay where they are." } else { "One copy of each file stays where it is." }
                            ))
                        {
                            self.dupes.remove();
                        }
                    });
                });
            }
            DupPhase::Done => {
                ui.add_space(4.0);
                card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(bold(format!("Freed {}", human_size(ds.freed as f64)), 24.0).color(p.success));
                        ui.add_space(10.0);
                        muted(ui, &format!("{} file{} moved out{}", count(ds.removed), plural(ds.removed), if ds.stopped { " · stopped early" } else { "" }));
                    });
                });
                if ds.binned > 0 {
                    ui.add_space(4.0);
                    info_box(ui, "They're in the Recycle Bin: empty it when you're happy to get the space back.");
                }
                if ds.aside > 0 {
                    ui.add_space(4.0);
                    info_box(ui, &format!("{} went to “{ORIGINALS_DIR}” folders (that drive has no Recycle Bin). Delete those folders when you're happy.", count(ds.aside)));
                }
                if !ds.problems.is_empty() {
                    egui::CollapsingHeader::new(RichText::new(format!("{} left alone", ds.problems.len())).color(p.danger)).id_salt("dup-problems").show(ui, |ui| {
                        for pr in ds.problems.iter().take(100) {
                            muted(ui, pr);
                        }
                    });
                }
                if !self.message.is_empty() {
                    info_box(ui, &self.message);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ds.removed > 0 && ui.button("↶  Undo").clicked() && hwnd.ask(&format!("Put back the {} file{} that were moved out?", ds.removed, plural(ds.removed))) {
                        let (restored, problems) = archive::undo_last();
                        self.dupes.reset();
                        self.message = format!("Put back {restored} file{}.{}", plural(restored), if problems.is_empty() { String::new() } else { format!("  {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) });
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary(ui, "Done", true).clicked() {
                            self.dupes.reset();
                        }
                    });
                });
            }
            DupPhase::Idle => {}
        }
    }

    // ------------------------------------------------------------------ history

    fn history_screen(&mut self, ui: &mut Ui, hwnd: Hwnd) {
        let p = pal(ui);
        let runs = self.history.clone().unwrap_or_default();
        let total: u64 = runs.iter().filter(|r| !r.undone).filter_map(|r| r.saved).sum();
        let active = runs.iter().filter(|r| !r.undone).count();
        ui.add_space(4.0);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(bold(format!("Saved {} in total", human_size(total as f64)), 24.0).color(p.success));
                ui.add_space(10.0);
                muted(ui, &format!("{} run{} kept · {} undone", count(active), plural(active), count(runs.len() - active)));
            });
            hint(ui, "Undo works for any run, as long as its originals are still in the Recycle Bin (or the “_Originals” folder).");
        });
        if !self.message.is_empty() {
            ui.add_space(4.0);
            info_box(ui, &self.message);
        }
        ui.add_space(6.0);
        if runs.is_empty() {
            muted(ui, "No runs yet.");
        }
        let mut undo = None;
        egui::Grid::new("runs").num_columns(5).spacing([24.0, 8.0]).striped(true).show(ui, |ui| {
            for h in ["When", "What", "Files", "Saved", ""] {
                ui.label(RichText::new(h).color(p.muted).strong());
            }
            ui.end_row();
            for r in &runs {
                let dim = |t: String| RichText::new(t).color(if r.undone { p.muted } else { p.text });
                ui.label(dim(r.when()));
                ui.label(dim(match r.kind.as_str() {
                    "duplicates" => "Duplicates removed".into(),
                    "similar" => "Similar photos removed".into(),
                    _ => "Compressed".to_string(),
                }));
                ui.label(dim(count(r.files)));
                ui.label(dim(if r.saved_text.is_empty() { "—".into() } else { r.saved_text.clone() }));
                ui.horizontal(|ui| {
                    if let Some(rep) = &r.report {
                        if ghost(ui, "Report").clicked() {
                            winutil::open_path(rep);
                        }
                    }
                    if r.undone {
                        ui.label(RichText::new("undone").color(p.muted));
                    } else if ghost(ui, "↶ Undo").clicked() {
                        undo = Some(r.clone());
                    }
                });
                ui.end_row();
            }
        });
        if let Some(r) = undo {
            let q = if r.kind == "compress" {
                format!("Undo the run of {}? The {} original{} come back and the compressed versions go to the Recycle Bin.", r.when(), r.files, plural(r.files))
            } else {
                format!("Undo the run of {}? The {} file{} that were moved out come back.", r.when(), r.files, plural(r.files))
            };
            if hwnd.ask(&q) {
                let (restored, problems) = archive::undo_run(&r.path);
                self.message = format!("Put back {restored} file{}.{}", plural(restored), if problems.is_empty() { String::new() } else { format!("  {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) });
                self.history = Some(archive::history());
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("← Back").clicked() {
                self.history = None;
                self.message.clear();
            }
            if ui.button("Open reports folder").clicked() {
                let dir = crate::settings::config_dir().join("Archive reports");
                let _ = std::fs::create_dir_all(&dir);
                winutil::open_path(&dir);
            }
        });
    }

    // ------------------------------------------------------------------ preview

    fn preview_screen(&mut self, ui: &mut Ui) {
        let p = pal(ui);
        let ctx = ui.ctx().clone();
        let Some(pv) = self.preview.as_mut() else { return };
        if let Some(rx) = &pv.rx {
            if let Ok(r) = rx.try_recv() {
                pv.rx = None;
                match r {
                    Ok(res) => {
                        let o = (texture(&ctx, "apv-orig", &res.original), [res.original.width(), res.original.height()]);
                        let c = match &res.converted {
                            Some(img) => (texture(&ctx, "apv-conv", img), [img.width(), img.height()]),
                            None => o.clone(),
                        };
                        pv.tex = Some([o, c]);
                        pv.result = Some(res);
                    }
                    Err(e) => pv.error = e,
                }
            }
        }
        let mut close = false;
        let mut rerun = false;
        let mut next = self.keys.right && pv.rx.is_none();
        let prev = self.keys.left && pv.rx.is_none() && pv.nth > 0;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(bold(format!("Preview · {}", file_name(&pv.item.path)), 16.0));
            ui.add_space(8.0);
            muted(ui, "Nothing is changed until you start compressing.");
        });
        // settings that affect this kind of file, right here
        ui.horizontal_wrapped(|ui| {
            match pv.action {
                Action::Video => {
                    muted(ui, "Video quality");
                    rerun |= chips(ui, &[("best", "Best"), ("high", "High"), ("small", "Smaller")], &mut self.o.video_quality, 3);
                }
                Action::Photo => {
                    rerun |= chips(ui, &[("avif", "AVIF"), ("jxl", "JPEG XL"), ("jxl_lossless", "JPEG XL lossless")], &mut self.o.photo_format, 3);
                }
                _ => {}
            }
            if matches!(pv.action, Action::Heic) || (pv.action == Action::Photo && self.o.photo_format != "jxl_lossless") {
                muted(ui, "Quality");
                ui.spacing_mut().slider_width = 140.0;
                let r = ui.add(egui::Slider::new(&mut self.o.photo_quality, 50..=95));
                rerun |= r.drag_stopped() || (r.changed() && !r.dragged());
            }
            ui.add_space(12.0);
            ui.checkbox(&mut pv.zoom, "100%");
        });
        if rerun {
            let mut set = Settings::load();
            set.archive = self.o.clone();
            let _ = set.save();
        }
        ui.horizontal(|ui| {
            if ui.button("← Back to results").clicked() {
                close = true;
            }
            if ui.add_enabled(pv.rx.is_none(), egui::Button::new("Try another file ›")).on_hover_text("← / → step through the files").clicked() {
                next = true;
            }
            if let Some(sample) = pv.result.as_ref().and_then(|r| r.sample.clone()) {
                if ui.button("▶  Play the sample").on_hover_text("Opens the encoded sample in your video player").clicked() {
                    winutil::open_path(&sample);
                }
                if ui.button("▶  Play the original").clicked() {
                    winutil::open_path(&pv.item.path);
                }
            }
        });
        if let Some(res) = &pv.result {
            ui.add_space(4.0);
            if let Some(k) = &res.kept {
                info_box(ui, &format!("This one would be left as it is: {k}."));
            } else if !res.note.is_empty() {
                hint(ui, &res.note);
            }
        }
        ui.add_space(4.0);
        // as tall as the picture needs at this width, within the window
        let max_h = (ctx.content_rect().height() - 520.0).max(220.0);
        let aspect = pv.tex.as_ref().map(|t| t[0].1[1] as f32 / t[0].1[0].max(1) as f32).unwrap_or(0.6);
        let card_h = ((ui.available_width() - 12.0) / 2.0 * aspect).clamp(200.0, max_h);
        match (&pv.result, &pv.tex) {
            (Some(res), Some(tex)) => {
                ui.columns(2, |cols| {
                    for (i, col) in cols.iter_mut().enumerate() {
                        let label = if i == 0 {
                            format!("ORIGINAL  ·  {}", human_size(res.before as f64))
                        } else if res.converted.is_none() {
                            "LEFT AS IT IS".to_string()
                        } else {
                            let projected = if pv.action == Action::Video { "about " } else { "" };
                            format!("NEW  ·  {projected}{}  (−{}%){}", human_size(res.after as f64), pct(res.after, res.before), res.vmaf.map(|v| format!("  ·  VMAF {v:.1}")).unwrap_or_default())
                        };
                        col.label(bold(label, 12.0).color(p.muted));
                        let (t, dims) = &tex[i];
                        egui::Frame::new().fill(p.surface2).corner_radius(10).show(col, |ui| {
                            ui.set_min_size(egui::vec2(ui.available_width(), card_h));
                            let natural = egui::vec2(dims[0] as f32, dims[1] as f32);
                            if !pv.zoom {
                                let avail = ui.available_size();
                                let s = (avail.x / natural.x).min(avail.y / natural.y).min(1.0);
                                ui.centered_and_justified(|ui| ui.add(egui::Image::new((t.id(), natural * s))));
                            } else {
                                // the converted frame/picture may be a different size: compare at the original's scale
                                let factor = (tex[0].1[0] as f32 / natural.x) / ui.ctx().pixels_per_point();
                                let mut sa = egui::ScrollArea::both().id_salt(("apv", i)).auto_shrink([false, false]).max_height(card_h);
                                if let Some(o) = pv.sync_to[i].take() {
                                    sa = sa.scroll_offset(o);
                                }
                                let out = sa.show(ui, |ui| ui.add(egui::Image::new((t.id(), natural * factor)).texture_options(egui::TextureOptions::NEAREST)));
                                let off = out.state.clamped_offset();
                                if (off - pv.offsets[i]).length() > 0.5 {
                                    pv.sync_to[1 - i] = Some(off);
                                }
                                pv.offsets[i] = off;
                            }
                        });
                    }
                });
            }
            _ if !pv.error.is_empty() => info_box(ui, &format!("Couldn't preview this file: {}", pv.error)),
            _ => {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    muted(ui, if pv.action == Action::Video { "Encoding a 6-second sample and measuring its quality…" } else { "Compressing with the current settings…" });
                });
                ui.add_space(40.0);
            }
        }
        if rerun && pv.rx.is_none() {
            let o = self.o.clone();
            Self::run_preview(&ctx, pv, &o);
        } else if rerun {
            pv.made_with = ArchiveOptions::default(); // re-run once the current one finishes
        }
        if pv.rx.is_none() && pv.result.is_some() && pv.made_with != self.o {
            let o = self.o.clone();
            Self::run_preview(&ctx, pv, &o);
        }
        let (act, nth) = (pv.action, pv.nth);
        if close {
            self.preview = None;
        } else if next || prev {
            self.preview = None;
            let st = self.last_state.clone();
            if let Some(st) = st {
                self.open_preview(&ctx, &st, act, if next { nth + 1 } else { nth - 1 });
            }
        }
    }
}

/// Where the space goes, per folder: one stacked bar each (videos, photos, ...), with what compressing would save.
fn space_chart(ui: &mut Ui, scan: &archive::ScanResult) {
    let p = pal(ui);
    let colors = kind_colors(ui.visuals().dark_mode);
    card(ui, |ui| {
        ui.set_width(ui.available_width());
        section(ui, "Where the space goes");
        let max = scan.space.iter().map(|f| f.total()).max().unwrap_or(1).max(1) as f32;
        let short = |f: &Path| -> String {
            scan.roots
                .iter()
                .find_map(|r| f.strip_prefix(r).ok().map(|rel| if rel.as_os_str().is_empty() { std::path::PathBuf::from(file_name(r)) } else { Path::new(&file_name(r)).join(rel) }))
                .unwrap_or_else(|| f.to_path_buf())
                .display()
                .to_string()
        };
        let label_w = 180.0;
        let value_w = 190.0;
        for (row, fs) in scan.space.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(egui::vec2(label_w, 22.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_width(label_w);
                    ui.add(egui::Label::new(short(&fs.folder)).truncate()).on_hover_text(fs.folder.display().to_string());
                });
                let bar_w = (ui.available_width() - value_w).max(80.0);
                let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 22.0), egui::Sense::hover());
                let total = fs.total() as f32;
                let full = bar_w * total / max;
                let kinds: Vec<usize> = (0..6).filter(|k| fs.bytes[*k] > 0).collect();
                let gap = 2.0;
                let usable = (full - gap * (kinds.len().saturating_sub(1)) as f32).max(1.0);
                let mut x = rect.left();
                let bar = egui::Rect::from_min_size(egui::pos2(rect.left(), rect.center().y - 7.0), egui::vec2(full, 14.0));
                for (i, k) in kinds.iter().enumerate() {
                    let w = (usable * fs.bytes[*k] as f32 / total).max(1.5);
                    let seg = egui::Rect::from_min_max(egui::pos2(x, bar.top()), egui::pos2((x + w).min(rect.right()), bar.bottom()));
                    let (first, last) = (i == 0, i + 1 == kinds.len());
                    let round = egui::CornerRadius { nw: if first { 4 } else { 0 }, sw: if first { 4 } else { 0 }, ne: if last { 4 } else { 0 }, se: if last { 4 } else { 0 } };
                    ui.painter().rect_filled(seg, round, colors[*k]);
                    // hover a bit taller than the segment
                    let hit = seg.expand2(egui::vec2(gap / 2.0, 4.0));
                    let pct = fs.bytes[*k] as f64 / total as f64 * 100.0;
                    ui.interact(hit, ui.scope_id().with(("space-seg", row, *k)), egui::Sense::hover())
                        .on_hover_text(format!("{}\n{}: {} ({pct:.0}%)", short(&fs.folder), archive::SPACE_KINDS[*k], human_size(fs.bytes[*k] as f64)));
                    x += w + gap;
                }
                // what compressing would free, as a thin line under the bar
                if fs.saving > 0 {
                    let sw = (bar_w * fs.saving as f32 / max).max(2.0);
                    let line = egui::Rect::from_min_size(egui::pos2(rect.left(), bar.bottom() + 2.0), egui::vec2(sw, 2.5));
                    ui.painter().rect_filled(line, 1.0, p.success);
                }
                let saving = if fs.saving > 0 { format!("  ·  −{}", human_size(fs.saving as f64)) } else { String::new() };
                ui.label(RichText::new(human_size(total as f64)).strong());
                ui.label(RichText::new(saving).color(p.success));
            });
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for k in 0..6 {
                if scan.space.iter().all(|f| f.bytes[k] == 0) {
                    continue;
                }
                let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().rect_filled(r, 3.0, colors[k]);
                ui.label(RichText::new(archive::SPACE_KINDS[k]).color(p.text).size(12.5));
                ui.add_space(8.0);
            }
            let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 12.0), egui::Sense::hover());
            ui.painter().rect_filled(egui::Rect::from_center_size(r.center(), egui::vec2(14.0, 2.5)), 1.0, p.success);
            ui.label(RichText::new("can be saved").color(p.text).size(12.5));
        });
    });
}

/// Reasons with counts, then the files (first 300).
fn notes_list(ui: &mut Ui, notes: &[archive::Note], id: &str) {
    let p = pal(ui);
    for (reason, n, b) in archive::reasons(notes).iter().take(12) {
        ui.label(format!("{}  ·  {reason}  ({})", count(*n), human_size(*b as f64)));
    }
    if notes.is_empty() {
        return;
    }
    egui::ScrollArea::vertical().id_salt(id).max_height(160.0).show(ui, |ui| {
        for n in notes.iter().take(300) {
            ui.horizontal(|ui| {
                let r = ui.add(egui::Label::new(RichText::new(n.path.display().to_string()).size(12.5)).truncate().sense(egui::Sense::click()));
                if r.on_hover_text(format!("{}\nDouble-click to show in Explorer", n.reason)).double_clicked() {
                    winutil::reveal(&n.path);
                }
            });
            ui.label(RichText::new(format!("      {}", n.reason)).color(p.muted).size(12.0));
        }
        if notes.len() > 300 {
            muted(ui, &format!("…and {} more (all of them are in the report)", count(notes.len() - 300)));
        }
    });
}
