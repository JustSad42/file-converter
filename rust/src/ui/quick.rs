//! Small progress window used by the Explorer right-click actions and presets.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use egui::{Margin, Ui, ViewportCommand};

use crate::formats::Kind;
use crate::jobs::{make_jobs, summary, Event, Job, Runner, Status};
use crate::media;
use crate::settings::Settings;
use crate::tray::Tray;
use crate::ui::dialogs::{Download, Outcome};
use crate::ui::main_window::{Inbox, Msg};
use crate::ui::table::JobList;
use crate::ui::{bold, card, ghost, muted, pal, Hwnd, Taskbar};
use crate::winutil;

/// key -> (file kind, title, settings tweak)
fn action(key: &str) -> Option<(Kind, &'static str, fn(&mut Settings))> {
    Some(match key {
        "img-jpg" => (Kind::Image, "Converting to JPG", |s| s.image.fmt = "jpg".into()),
        "img-png" => (Kind::Image, "Converting to PNG", |s| s.image.fmt = "png".into()),
        "img-webp" => (Kind::Image, "Converting to WebP", |s| s.image.fmt = "webp".into()),
        "img-pdf" => (Kind::Image, "Converting to PDF", |s| s.image.fmt = "pdf".into()),
        "img-compress" => (Kind::Image, "Compressing images", |s| s.image.fmt = "same".into()),
        "vid-mp4" => (Kind::Video, "Converting to MP4", |s| {
            s.video.fmt = "mp4".into();
            s.video.compress_mb = 0;
            s.video.vcodec = "copy".into();
        }),
        "vid-mkv" => (Kind::Video, "Converting to MKV", |s| {
            s.video.fmt = "mkv".into();
            s.video.compress_mb = 0;
            s.video.vcodec = "copy".into();
        }),
        "vid-mov" => (Kind::Video, "Converting to MOV", |s| {
            s.video.fmt = "mov".into();
            s.video.compress_mb = 0;
            s.video.vcodec = "copy".into();
        }),
        "vid-h264" => (Kind::Video, "Converting to H.264", |s| {
            s.video.tracks = None;
            s.video.fmt = "mp4".into();
            s.video.compress_mb = 0;
            s.video.join = false;
            s.video.vcodec = "h264".into();
        }),
        "vid-audio" => (Kind::Video, "Extracting audio", |s| s.video.fmt = "audio".into()),
        "vid-mp3" => (Kind::Video, "Extracting audio as MP3", |s| s.video.fmt = "mp3".into()),
        "vid-gif" => (Kind::Video, "Making GIF", |s| s.video.fmt = "gif".into()),
        "aud-mp3" => (Kind::Audio, "Converting to MP3", |s| s.audio.fmt = "mp3".into()),
        "aud-m4a" => (Kind::Audio, "Converting to M4A", |s| s.audio.fmt = "m4a".into()),
        "aud-wav" => (Kind::Audio, "Converting to WAV", |s| s.audio.fmt = "wav".into()),
        "aud-flac" => (Kind::Audio, "Converting to FLAC", |s| s.audio.fmt = "flac".into()),
        "pdf-png" => (Kind::Pdf, "Saving pages as PNG", |s| s.pdf.fmt = "png".into()),
        "pdf-jpg" => (Kind::Pdf, "Saving pages as JPG", |s| s.pdf.fmt = "jpg".into()),
        "pdf-compress" => (Kind::Pdf, "Compressing PDF", |s| s.pdf.fmt = "compress".into()),
        "pdf-merge" => (Kind::Pdf, "Merging PDFs", |s| s.pdf.fmt = "merge".into()),
        _ => return None,
    })
}

/// (title, kinds it applies to, settings) for a right-click action or preset; None if it no longer exists.
pub fn quick_for(act: Option<&str>, preset: Option<&str>) -> Option<(String, HashSet<Kind>, Settings)> {
    let mut base = Settings::load();
    base.out_dir.clear(); // right-click actions always save next to the original
    base.image.combine_pdf = false;
    base.video.join = false;
    if let Some((kind, title, tweak)) = act.and_then(action) {
        tweak(&mut base);
        // merging needs every selected PDF in one batch
        return Some((title.to_string(), HashSet::from([kind]), base));
    }
    let name = preset?;
    if !base.presets.contains_key(name) {
        return None;
    }
    let mut s = base.with_preset(name);
    s.out_dir.clear();
    s.image.combine_pdf = false;
    s.video.join = false;
    let mut kinds: HashSet<Kind> = base.preset_kinds(name).into_iter().collect();
    if kinds.is_empty() {
        kinds = Kind::ALL.into_iter().collect();
    }
    Some((format!("Applying “{name}”"), kinds, s))
}

pub struct QuickApp {
    title: String,
    kinds: HashSet<Kind>,
    s: Settings,
    list: JobList,
    runner: Runner,
    rx: Option<Receiver<Event>>,
    queue: Vec<u64>,
    mine: Vec<u64>,
    collect_due: Option<Instant>,
    head: String,
    finished: bool,
    can_open: bool,
    started_at: Instant,
    inbox: Inbox,
    hwnd: Hwnd,
    taskbar: Taskbar,
    tray: Option<Tray>,
    download: Option<Download>,
}

impl QuickApp {
    pub fn new(cc: &eframe::CreationContext<'_>, title: String, kinds: HashSet<Kind>, s: Settings, files: Vec<PathBuf>, inbox: Inbox) -> Self {
        crate::ui::setup(&cc.egui_ctx);
        let hwnd = Hwnd(crate::ui::hwnd_of(cc));
        let mut app = Self {
            head: format!("{title}…"),
            title,
            kinds,
            s,
            list: JobList::default(),
            runner: Runner::default(),
            rx: None,
            queue: vec![],
            mine: vec![],
            collect_due: None,
            finished: false,
            can_open: false,
            started_at: Instant::now(),
            inbox,
            taskbar: Taskbar::new(hwnd.0),
            hwnd,
            tray: None,
            download: None,
        };
        app.receive(files);
        app
    }

    fn receive(&mut self, files: Vec<PathBuf>) {
        let jobs = make_jobs(&files);
        let ids: Vec<(u64, Kind)> = jobs.iter().map(|j| (j.id, j.kind)).collect();
        let before: HashSet<u64> = self.list.jobs.iter().map(|j| j.id).collect();
        self.list.add(jobs);
        for (id, kind) in ids {
            if before.contains(&id) || self.list.get(id).is_none() {
                continue;
            }
            if self.kinds.contains(&kind) {
                self.queue.push(id);
            } else {
                self.list.apply(&Event::Finished {
                    id,
                    status: Status::Skipped,
                    out: None,
                    note: format!("this action doesn't apply to {} files", kind.key()),
                });
            }
        }
        if !self.runner.busy() {
            // Explorer starts one process per selected file; wait briefly so they all arrive.
            self.collect_due = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.runner.busy() || self.download.is_some() {
            return;
        }
        if self.queue.is_empty() {
            return self.batch_done(ctx);
        }
        let needs_ff = self.queue.iter().any(|id| self.list.get(*id).is_some_and(|j| j.kind.is_media()));
        if needs_ff && media::find_ffmpeg().is_none() {
            if self.hwnd.ask_custom(
                "One-time download",
                "Converting audio and video needs FFmpeg, a free open-source tool.\n\nFile Converter can download it now (about 110 MB, one time only).",
                "Download",
                "Cancel",
            ) {
                self.download = Some(Download::ffmpeg(ctx));
                return;
            }
            let media_ids: Vec<u64> = self.queue.iter().copied().filter(|id| self.list.get(*id).is_some_and(|j| j.kind.is_media())).collect();
            for id in &media_ids {
                self.list.apply(&Event::Finished { id: *id, status: Status::Failed, out: None, note: "FFmpeg isn't installed".into() });
            }
            self.mine.extend(&media_ids);
            self.queue.retain(|id| !media_ids.contains(id));
            if self.queue.is_empty() {
                return self.batch_done(ctx);
            }
        }
        let batch: Vec<u64> = std::mem::take(&mut self.queue);
        self.mine.extend(&batch);
        let jobs: Vec<Job> = self.list.jobs.iter().filter(|j| batch.contains(&j.id)).cloned().collect();
        self.head = format!("{}…", self.title);
        self.finished = false;
        let c = ctx.clone();
        self.rx = Some(self.runner.start(jobs, self.s.clone(), move || c.request_repaint()));
    }

    fn batch_done(&mut self, ctx: &egui::Context) {
        if !self.queue.is_empty() {
            return self.start(ctx);
        }
        let jobs: Vec<&Job> = self.list.jobs.iter().collect();
        let mut text = summary(&jobs);
        if self.s.general.copy_result {
            let outs: Vec<PathBuf> = jobs.iter().filter(|j| j.status == Status::Done).filter_map(|j| j.out.clone()).collect();
            if !crate::clip::copy_files(&outs).is_empty() {
                text.push_str("  ·  copied, ready to paste");
            }
        }
        self.head = text.clone();
        self.finished = true;
        self.taskbar.clear();
        crate::ui::flash(self.hwnd.0);
        let focused = ctx.input(|i| i.focused);
        if Settings::load().general.notify && (!focused || self.started_at.elapsed() > Duration::from_secs(15)) {
            let tray = Tray::new(&self.title, true, |_| {});
            if let Some(t) = &tray {
                t.notify(&self.title, &text);
            }
            self.tray = tray;
        }
    }

    fn done_fraction(&self) -> f32 {
        let mine: Vec<&Job> = self.list.jobs.iter().filter(|j| self.kinds.contains(&j.kind)).collect();
        if mine.is_empty() {
            return if self.finished { 1.0 } else { 0.0 };
        }
        let done: f32 = mine
            .iter()
            .map(|j| match j.status {
                Status::Waiting => 0.0,
                Status::Running => j.progress.unwrap_or(0.0),
                _ => 1.0,
            })
            .sum();
        done / mine.len() as f32
    }
}

impl eframe::App for QuickApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for m in self.inbox_take() {
            if let Msg::Files(f) = m {
                self.receive(f.into_iter().map(PathBuf::from).collect());
            }
        }
        if let Some(rx) = &self.rx {
            let events: Vec<Event> = rx.try_iter().collect();
            let mut all = false;
            for e in &events {
                self.list.apply(e);
                if let Event::Finished { status: Status::Done, .. } = e {
                    self.can_open = true;
                }
                all |= matches!(e, Event::AllDone);
            }
            self.taskbar.set(self.done_fraction() as f64);
            if all {
                self.rx = None;
                self.batch_done(ctx);
            }
        }
        if let Some(t) = self.collect_due {
            if Instant::now() >= t {
                self.collect_due = None;
                self.start(ctx);
            } else {
                ctx.request_repaint_after(t - Instant::now());
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) {
            self.runner.cancel();
            if let Some(t) = &self.tray {
                t.remove_icon();
            }
        }
        if let Some(d) = &mut self.download {
            match d.show(&ctx) {
                Outcome::Open => {}
                Outcome::Done(Ok(_)) => {
                    self.download = None;
                    self.start(&ctx);
                }
                _ => {
                    self.download = None;
                    // treat like "no FFmpeg": the media files fail with a clear note
                    let ids: Vec<u64> = self.queue.iter().copied().filter(|id| self.list.get(*id).is_some_and(|j| j.kind.is_media())).collect();
                    for id in &ids {
                        self.list.apply(&Event::Finished { id: *id, status: Status::Failed, out: None, note: "FFmpeg isn't installed".into() });
                    }
                    self.queue.retain(|id| !ids.contains(id));
                    self.start(&ctx);
                }
            }
        }
        let p = pal(ui);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(Margin { left: 20, right: 20, top: 16, bottom: 18 })).show(ui, |ui| {
            ui.label(bold(&self.head, 18.0));
            muted(ui, "Saving next to the original files.");
            let h = ui.available_height() - 70.0;
            card(ui, |ui| {
                ui.set_min_size(egui::vec2(ui.available_width(), h));
                ui.set_max_height(h);
                self.list.show(ui, false);
            });
            ui.add(egui::ProgressBar::new(self.done_fraction()).desired_height(8.0).fill(pal(ui).accent));
            ui.horizontal(|ui| {
                if ghost(ui, "Open full app").on_hover_text("Change quality, size limits and more").clicked() {
                    let files: Vec<String> = self.list.jobs.iter().map(|j| j.src.to_string_lossy().into_owned()).collect();
                    winutil::spawn_self(&files);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let busy = self.runner.busy() || self.collect_due.is_some();
                    if ui.button(if busy { "Cancel" } else { "Close" }).clicked() {
                        if busy {
                            self.queue.clear();
                            self.collect_due = None;
                            self.runner.cancel();
                        } else {
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                    }
                    if ui.add_enabled(self.can_open, egui::Button::new("Open folder")).clicked() {
                        if let Some(o) = self.list.jobs.iter().rev().filter(|j| self.mine.contains(&j.id)).find_map(|j| j.out.clone()) {
                            winutil::open_folder(&o);
                        }
                    }
                });
            });
        });
    }
}

impl QuickApp {
    fn inbox_take(&self) -> Vec<Msg> {
        self.inbox.take()
    }
}
