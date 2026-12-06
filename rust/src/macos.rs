//! macOS window for the shared conversion queue.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Receiver;

use egui::{Button, ComboBox, ProgressBar, Ui};

use crate::formats::{self, Kind};
use crate::images::{self, Loaded};
use crate::jobs::{self, Event, Job, Runner, Status};
use crate::settings::Settings;

pub fn run() -> eframe::Result {
    let icon = image::load_from_memory(include_bytes!("../../assets/icon.ico"))
        .ok()
        .map(|image| {
            let image = image.into_rgba8();
            egui::IconData {
                width: image.width(),
                height: image.height(),
                rgba: image.into_raw(),
            }
        });
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([780.0, 540.0])
        .with_min_inner_size([580.0, 420.0]);
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon);
    }
    eframe::run_native(
        "File Converter",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|_| Ok(Box::new(Converter::new()))),
    )
}

const PDF_FORMATS: &[(&str, &str)] = &[("compress", "Compress PDF"), ("merge", "Merge PDFs")];
const EXTRA_VIDEO_FORMATS: &[(&str, &str)] = &[("audio", "Extract audio"), ("gif", "GIF")];

struct Converter {
    settings: Settings,
    jobs: Vec<Job>,
    runner: Runner,
    events: Option<Receiver<Event>>,
    notice: String,
}

impl Converter {
    fn new() -> Self {
        let mut settings = Settings::load();
        if !PDF_FORMATS.iter().any(|(key, _)| *key == settings.pdf.fmt) {
            settings.pdf.fmt = "compress".into();
        }
        if settings.image.fmt == "heic" {
            settings.image.fmt = "jpg".into();
        }
        let mut app = Self {
            settings,
            jobs: Vec::new(),
            runner: Runner::default(),
            events: None,
            notice: String::new(),
        };
        app.add_paths(std::env::args_os().skip(1).map(PathBuf::from).collect());
        app
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let previous_count = self.jobs.len();
        for job in jobs::make_jobs(&paths) {
            if !self.jobs.iter().any(|queued| queued.src == job.src) {
                self.jobs.push(job);
            }
        }
        self.notice = if self.jobs.len() == previous_count {
            "No new supported files to add.".into()
        } else {
            String::new()
        };
    }

    fn receive_events(&mut self) {
        let Some(events) = &self.events else { return };
        for event in events.try_iter() {
            let id = match &event {
                Event::Started(id) | Event::Progress(id, _) | Event::Finished { id, .. } => *id,
                Event::AllDone => {
                    self.events = None;
                    return;
                }
            };
            let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) else {
                continue;
            };
            match event {
                Event::Started(_) => job.status = Status::Running,
                Event::Progress(_, progress) => job.progress = Some(progress),
                Event::Finished {
                    status, out, note, ..
                } => {
                    job.status = status;
                    job.out = out;
                    job.note = note;
                    job.progress = None;
                }
                Event::AllDone => unreachable!(),
            }
        }
    }

    fn start(&mut self, ctx: egui::Context) {
        for job in &mut self.jobs {
            job.status = Status::Waiting;
            job.out = None;
            job.note.clear();
            job.progress = None;
        }
        self.notice = self
            .settings
            .save()
            .err()
            .map(|error| format!("Couldn't save settings: {error}"))
            .unwrap_or_default();
        self.events = Some(self.runner.start(
            self.jobs.clone(),
            self.settings.clone(),
            move || ctx.request_repaint(),
        ));
    }

    fn options(&mut self, ui: &mut Ui) {
        let has = |kind| self.jobs.iter().any(|job| job.kind == kind);
        if has(Kind::Image) {
            ui.horizontal_wrapped(|ui| {
                let opts = &mut self.settings.image;
                format_picker(
                    ui,
                    "Images",
                    &mut opts.fmt,
                    formats::IMAGE_OUT
                        .iter()
                        .copied()
                        .filter(|(key, _)| *key != "heic"),
                );
                ui.add(egui::Slider::new(&mut opts.quality, 1..=100).text("Quality"));
                ui.checkbox(&mut opts.strip_metadata, "Strip metadata");
            });
        }
        if has(Kind::Video) {
            format_picker(
                ui,
                "Video",
                &mut self.settings.video.fmt,
                formats::VIDEO_OUT
                    .iter()
                    .chain(EXTRA_VIDEO_FORMATS)
                    .copied(),
            );
        }
        if has(Kind::Audio) {
            format_picker(
                ui,
                "Audio",
                &mut self.settings.audio.fmt,
                formats::AUDIO_OUT.iter().copied(),
            );
        }
        if has(Kind::Pdf) {
            format_picker(
                ui,
                "PDF",
                &mut self.settings.pdf.fmt,
                PDF_FORMATS.iter().copied(),
            );
        }
        if self.jobs.iter().any(|job| job.kind.is_media()) && crate::media::find_ffmpeg().is_none()
        {
            ui.label("For audio and video, install FFmpeg in Terminal with brew install ffmpeg.");
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("Output folder…").clicked() {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.settings.out_dir = folder.to_string_lossy().into_owned();
                }
            }
            if self.settings.out_dir.is_empty() {
                ui.label("Beside the originals");
            } else {
                ui.label(&self.settings.out_dir);
                if ui.button("Reset").clicked() {
                    self.settings.out_dir.clear();
                }
            }
        });
    }
}

impl eframe::App for Converter {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.receive_events();
        let busy = self.events.is_some();
        if !busy {
            let files = ui.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .map(|file| file.path().to_path_buf())
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            });
            self.add_paths(files);
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("File Converter");
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, Button::new("Add files…")).clicked() {
                    self.add_paths(rfd::FileDialog::new().pick_files().unwrap_or_default());
                }
                if ui
                    .add_enabled(!busy && !self.jobs.is_empty(), Button::new("Clear"))
                    .clicked()
                {
                    self.jobs.clear();
                    self.notice.clear();
                }
                if busy {
                    if ui.button("Cancel").clicked() {
                        self.runner.cancel();
                    }
                } else if ui
                    .add_enabled(!self.jobs.is_empty(), Button::new("Convert"))
                    .clicked()
                {
                    self.start(ui.ctx().clone());
                }
            });
            if !self.notice.is_empty() {
                ui.label(&self.notice);
            }
            if self.jobs.is_empty() {
                ui.label("Drop images, audio, video, or PDFs here.");
                return;
            }
            ui.add_enabled_ui(!busy, |ui| self.options(ui));
            ui.separator();
            let mut remove = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                for job in &self.jobs {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(formats::file_name(&job.src))
                            .on_hover_text(job.src.display().to_string());
                        ui.label(match job.status {
                            Status::Waiting => "Ready",
                            Status::Running => "Converting",
                            Status::Done => "Done",
                            Status::Skipped => "Skipped",
                            Status::Failed => "Failed",
                            Status::Cancelled => "Cancelled",
                        });
                        if let Some(progress) = job.progress {
                            ui.add(
                                ProgressBar::new(progress)
                                    .desired_width(120.0)
                                    .show_percentage(),
                            );
                        }
                        if let Some(out) = job.out.as_ref().filter(|_| job.status == Status::Done) {
                            if ui.small_button("Show in Finder").clicked() {
                                let _ = Command::new("/usr/bin/open").arg("-R").arg(out).spawn();
                            }
                        }
                        if ui
                            .add_enabled(!busy, Button::new("Remove").small())
                            .clicked()
                        {
                            remove = Some(job.id);
                        }
                    });
                    if !job.note.is_empty() {
                        ui.label(&job.note);
                    }
                    ui.separator();
                }
            });
            if let Some(id) = remove {
                self.jobs.retain(|job| job.id != id);
            }
        });
    }
}

fn format_picker<'a>(
    ui: &mut Ui,
    label: &str,
    value: &mut String,
    choices: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) {
    let selected = choices
        .clone()
        .find(|(key, _)| *key == value)
        .map(|(_, name)| name)
        .unwrap_or(value);
    ComboBox::from_label(label)
        .selected_text(selected)
        .show_ui(ui, |ui| {
            for (key, name) in choices {
                ui.selectable_value(value, key.to_owned(), name);
            }
        });
}

/// Use Image I/O via the system sips tool for HEIC and other native image formats.
pub fn decode_image(src: &Path) -> images::Result<Loaded> {
    let dir = std::env::temp_dir().join(format!("file-converter-image-{:016x}", fastrand::u64(..)));
    std::fs::create_dir(&dir).map_err(|error| error.to_string())?;
    let output = dir.join("image.png");
    let result = (|| {
        let src = src.canonicalize().map_err(|error| error.to_string())?;
        let status = Command::new("/usr/bin/sips")
            .args(["-s", "format", "png"])
            .arg(src)
            .arg("--out")
            .arg(&output)
            .output()
            .map_err(|error| error.to_string())?;
        if !status.status.success() {
            return Err("macOS couldn't decode the image.".into());
        }
        let data = std::fs::read(&output).map_err(|error| error.to_string())?;
        images::decode_bytes(&data, false)
    })();
    let _ = std::fs::remove_dir_all(dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{media, pdf};

    #[test]
    fn converts_images_and_media_on_macos() -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("file-converter-test-{:016x}", fastrand::u64(..)));
        std::fs::create_dir(&dir)?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let png = dir.join("image.png");
            image::RgbImage::from_pixel(32, 32, image::Rgb([20, 100, 240])).save(&png)?;
            let mut opts = crate::settings::ImageOptions {
                fmt: "webp".into(),
                ..Default::default()
            };
            let (webp, _) = images::convert_image(&png, Some(&dir), &opts, None, None)?;
            assert_eq!(image::open(webp)?.width(), 32);
            opts.fmt = "pdf".into();
            let (document, _) = images::convert_image(&png, Some(&dir), &opts, None, None)?;
            assert_eq!(pdf::page_count(&document)?, 1);
            assert_eq!(decode_image(&png)?.img.width(), 32);
            assert!(png.is_file());

            if let Some((ffmpeg, _)) = media::find_ffmpeg() {
                let wav = dir.join("sample.wav");
                assert!(Command::new(ffmpeg)
                    .args([
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:duration=0.15"
                    ])
                    .arg(&wav)
                    .status()?
                    .success());
                let opts = crate::settings::MediaOptions {
                    fmt: "flac".into(),
                    ..Default::default()
                };
                let (flac, _) = media::convert_media(
                    &wav,
                    true,
                    Some(&dir),
                    &opts,
                    &|_| {},
                    &media::Control::default(),
                    &media::Edit::default(),
                    None,
                )
                .map_err(|error| format!("{error:?}"))?;
                assert!(
                    media::probe(&flac)
                        .map_err(|error| format!("{error:?}"))?
                        .duration
                        > 0.0
                );
                assert!(wav.is_file());
            } else if std::env::var_os("CI").is_some() {
                return Err("CI needs both FFmpeg and FFprobe for the macOS media test".into());
            }
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(dir);
        result
    }
}
