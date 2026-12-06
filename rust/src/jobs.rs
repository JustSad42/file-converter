//! Jobs (one per file) and the background runner shared by every window.
//! Images run in parallel on all cores; audio/video one at a time; PDFs on their own thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use crate::formats::{kind_of, render_name, Kind};
use crate::media::{self, MediaError};
use crate::settings::Settings;
use crate::{history, images, pdf};
#[cfg(windows)]
use crate::winutil;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Running,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub src: PathBuf,
    pub kind: Kind,
    pub status: Status,
    pub out: Option<PathBuf>,
    pub note: String,
    pub error: String,
    pub edit: media::Edit,         // video/audio trim & rotate
    pub img_edit: images::ImageEdit, // optional crop/rotate/flip
    pub fmt: String,               // per-file format override ("" = use the panel's choice)
    pub progress: Option<f32>,
    pub size: u64,
    pub out_size: u64,
}

impl Job {
    pub fn new(src: PathBuf, kind: Kind) -> Self {
        let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            src,
            kind,
            status: Status::Waiting,
            out: None,
            note: String::new(),
            error: String::new(),
            edit: Default::default(),
            img_edit: Default::default(),
            fmt: String::new(),
            progress: None,
            size,
            out_size: 0,
        }
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() && !p.is_symlink() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Jobs for every supported file in `paths` (folders are searched, subfolders included).
pub fn make_jobs(paths: &[PathBuf]) -> Vec<Job> {
    let mut jobs = vec![];
    for p in paths {
        if p.is_dir() {
            let mut files = vec![];
            walk(p, &mut files);
            jobs.extend(make_jobs(&files));
        } else if p.is_file() {
            if let Some(k) = kind_of(p) {
                jobs.push(Job::new(p.clone(), k));
            }
        }
    }
    jobs
}

#[derive(Clone, Debug)]
pub enum Event {
    Started(u64),
    Progress(u64, f32),
    Finished { id: u64, status: Status, out: Option<PathBuf>, note: String },
    AllDone,
}

type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct Ctx {
    tx: Sender<Event>,
    notify: Notify,
    s: Arc<Settings>,
    batch: String,
    numbers: Arc<std::collections::HashMap<u64, usize>>,
    ctl: media::Control,
}

impl Ctx {
    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        (self.notify)();
    }

    fn finished(&self, id: u64, status: Status, out: Option<PathBuf>, note: impl Into<String>) {
        self.send(Event::Finished { id, status, out, note: note.into() });
    }

    fn dest(&self, job: &Job) -> PathBuf {
        let folder = if self.s.out_dir.is_empty() {
            job.src.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            PathBuf::from(&self.s.out_dir)
        };
        let sub = self.s.general.subfolder.trim().trim_matches(['\\', '/']);
        if sub.is_empty() {
            folder
        } else {
            folder.join(sub)
        }
    }

    fn name(&self, job: &Job, fmt: &str) -> Option<String> {
        render_name(&self.s.general.name_pattern, &job.src, *self.numbers.get(&job.id).unwrap_or(&1), fmt)
    }

    /// Post-processing after success: copy dates, optionally recycle originals, record history.
    fn done(&self, jobs: &[&Job], out: PathBuf, note: String) {
        let mut notes = vec![];
        if !note.is_empty() {
            notes.push(note);
        }
        if self.s.general.keep_dates {
            #[cfg(windows)]
            winutil::copy_file_dates(&jobs[0].src, &out);
            #[cfg(target_os = "macos")]
            if let Ok(meta) = std::fs::metadata(&jobs[0].src) {
                let _ = filetime::set_file_times(&out,
                    filetime::FileTime::from_last_access_time(&meta),
                    filetime::FileTime::from_last_modification_time(&meta));
            }
        }
        #[allow(unused_mut)]
        let mut recycled = false;
        #[cfg(windows)]
        if self.s.general.recycle_originals {
            let srcs: Vec<PathBuf> = jobs.iter().map(|j| j.src.clone()).collect();
            if winutil::recycle(&srcs) {
                notes.push("original moved to Recycle Bin".into());
                recycled = true;
            }
        }
        let note = notes.join("; ");
        let srcs: Vec<PathBuf> = jobs.iter().map(|j| j.src.clone()).collect();
        history::record(&self.batch, &srcs, &out, &note, recycled);
        for j in jobs {
            self.finished(j.id, Status::Done, Some(out.clone()), note.clone());
        }
    }

    fn result(&self, job: &Job, r: Result<(PathBuf, String), String>) {
        match r {
            Ok((out, note)) if out == job.src => self.finished(job.id, Status::Skipped, Some(out), note),
            Ok((out, note)) => self.done(&[job], out, note),
            Err(e) => self.finished(job.id, Status::Failed, None, e),
        }
    }

    /// Several inputs -> one output (combined PDF, joined video/audio, merged PDF).
    fn group(&self, jobs: &[Job], work: impl FnOnce() -> Result<(PathBuf, String), MediaError>) {
        for j in jobs {
            self.send(Event::Started(j.id));
        }
        match work() {
            Ok((out, note)) => {
                let refs: Vec<&Job> = jobs.iter().collect();
                self.done(&refs, out, note);
            }
            Err(MediaError::Cancelled) => jobs.iter().for_each(|j| self.finished(j.id, Status::Cancelled, None, "")),
            Err(MediaError::Failed(e)) => jobs.iter().for_each(|j| self.finished(j.id, Status::Failed, None, e.clone())),
        }
    }
}

fn media_err(e: MediaError) -> Result<(PathBuf, String), String> {
    match e {
        MediaError::Cancelled => Err("\u{0}cancelled".into()),
        MediaError::Failed(s) => Err(s),
    }
}

#[derive(Clone, Default)]
pub struct Runner {
    ctl: media::Control,
    busy: Arc<AtomicBool>,
}

impl Runner {
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.ctl.cancel();
    }

    /// Start converting `jobs` in the background. Events arrive on the returned channel;
    /// `notify` is called after each one (e.g. to repaint the window).
    pub fn start(&self, jobs: Vec<Job>, settings: Settings, notify: impl Fn() + Send + Sync + 'static) -> Receiver<Event> {
        let (tx, rx) = channel();
        self.ctl.reset();
        self.busy.store(true, Ordering::SeqCst);
        let numbers = jobs.iter().enumerate().map(|(i, j)| (j.id, i + 1)).collect();
        let ctx = Ctx {
            tx,
            notify: Arc::new(notify),
            s: Arc::new(settings),
            batch: history::new_batch(),
            numbers: Arc::new(numbers),
            ctl: self.ctl.clone(),
        };
        let busy = self.busy.clone();
        std::thread::spawn(move || {
            run_all(&ctx, jobs);
            busy.store(false, Ordering::SeqCst);
            ctx.send(Event::AllDone);
        });
        rx
    }
}

fn run_all(ctx: &Ctx, jobs: Vec<Job>) {
    let (mut img_jobs, rest): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| j.kind == Kind::Image);
    let (pdf_jobs, media_jobs): (Vec<Job>, Vec<Job>) = rest.into_iter().partition(|j| j.kind == Kind::Pdf);
    std::thread::scope(|scope| {
        let c1 = ctx.clone();
        scope.spawn(move || run_media(&c1, media_jobs));
        let c2 = ctx.clone();
        scope.spawn(move || run_pdfs(&c2, pdf_jobs));

        let s = &ctx.s;
        if s.image.fmt == "pdf" && s.image.combine_pdf {
            let combine: Vec<Job> = img_jobs.iter().filter(|j| j.fmt.is_empty()).cloned().collect();
            if combine.len() > 1 {
                let items: Vec<(PathBuf, Option<images::ImageEdit>)> =
                    combine.iter().map(|j| (j.src.clone(), Some(j.img_edit.clone()).filter(|e| e.active()))).collect();
                let dest = ctx.dest(&combine[0]);
                let name = ctx.name(&combine[0], "pdf");
                ctx.group(&combine, || images::combine_to_pdf(&items, Some(&dest), &s.image, name.as_deref()).map_err(MediaError::Failed));
                img_jobs.retain(|j| !j.fmt.is_empty());
            }
        }
        if !img_jobs.is_empty() {
            let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).saturating_sub(1).clamp(1, 8);
            let next = AtomicUsize::new(0);
            let img_jobs = &img_jobs;
            std::thread::scope(|inner| {
                for _ in 0..workers.min(img_jobs.len()) {
                    inner.spawn(|| loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(job) = img_jobs.get(i) else { break };
                        run_image(ctx, job);
                    });
                }
            });
        }
    });
}

fn opts_for<T: Clone>(job: &Job, opts: &T, set: impl Fn(&mut T, &str)) -> T {
    let mut o = opts.clone();
    if !job.fmt.is_empty() {
        set(&mut o, &job.fmt);
    }
    o
}

fn run_image(ctx: &Ctx, job: &Job) {
    if ctx.ctl.cancelled() {
        return ctx.finished(job.id, Status::Cancelled, None, "");
    }
    ctx.send(Event::Started(job.id));
    let opts = opts_for(job, &ctx.s.image, |o, f| {
        o.fmt = f.into();
        o.combine_pdf = false;
    });
    let dest = ctx.dest(job);
    let name = ctx.name(job, &opts.fmt);
    let edit = Some(&job.img_edit).filter(|e| e.active());
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| images::convert_image(&job.src, Some(&dest), &opts, edit, name.as_deref())))
        .unwrap_or_else(|_| Err("Something went wrong while converting this image.".into()));
    ctx.result(job, r);
}

fn run_pdfs(ctx: &Ctx, mut jobs: Vec<Job>) {
    let s = &ctx.s;
    if s.pdf.fmt == "merge" {
        let merge: Vec<Job> = jobs.iter().filter(|j| j.fmt.is_empty()).cloned().collect();
        if merge.len() > 1 {
            let srcs: Vec<PathBuf> = merge.iter().map(|j| j.src.clone()).collect();
            let dest = ctx.dest(&merge[0]);
            let name = ctx.name(&merge[0], "pdf");
            ctx.group(&merge, || pdf::merge(&srcs, Some(&dest), name.as_deref()).map_err(MediaError::Failed));
            jobs.retain(|j| !j.fmt.is_empty());
        }
    }
    for job in &jobs {
        if ctx.ctl.cancelled() {
            ctx.finished(job.id, Status::Cancelled, None, "");
            continue;
        }
        ctx.send(Event::Started(job.id));
        let opts = opts_for(job, &s.pdf, |o, f| o.fmt = f.into());
        let dest = ctx.dest(job);
        let r = match opts.fmt.as_str() {
            #[cfg(windows)]
            "png" | "jpg" => {
                let name = ctx.name(job, &opts.fmt);
                let id = job.id;
                pdf::to_images(&job.src, Some(&dest), &opts, name.as_deref(), &|p| ctx.send(Event::Progress(id, p)))
            }
            #[cfg(target_os = "macos")]
            "png" | "jpg" => Err("PDF page export requires Windows. Choose Compress PDF or Merge into one.".into()),
            "merge" => Ok((job.src.clone(), "add at least two PDFs to merge".into())),
            _ => pdf::compress(&job.src, Some(&dest), &opts, ctx.name(job, "pdf").as_deref()),
        };
        ctx.result(job, r);
    }
}

fn run_media(ctx: &Ctx, mut jobs: Vec<Job>) {
    let s = &ctx.s;
    let (v, a) = (&s.video, &s.audio);
    let videos: Vec<Job> = jobs.iter().filter(|j| j.kind == Kind::Video && j.fmt.is_empty()).cloned().collect();
    let joinable = !media::ENCODED_AUDIO.contains(&v.fmt.as_str()) && v.fmt != "audio" && v.fmt != "gif";
    if videos.len() > 1 && v.join && v.compress_mb == 0 && joinable && (v.vcodec == "copy" || v.vcodec.is_empty()) {
        let items: Vec<(PathBuf, media::Edit)> = videos.iter().map(|j| (j.src.clone(), j.edit.clone())).collect();
        let dest = ctx.dest(&videos[0]);
        let name = ctx.name(&videos[0], &v.fmt);
        let ids: Vec<u64> = videos.iter().map(|j| j.id).collect();
        let prog = |p: f32| ids.iter().for_each(|id| ctx.send(Event::Progress(*id, p)));
        ctx.group(&videos, || media::join_videos(&items, Some(&dest), v, &prog, &ctx.ctl, name.as_deref()));
        jobs.retain(|j| !(j.kind == Kind::Video && j.fmt.is_empty()));
    }
    let tracks: Vec<Job> = jobs.iter().filter(|j| j.kind == Kind::Audio && j.fmt.is_empty()).cloned().collect();
    if tracks.len() > 1 && a.join {
        let items: Vec<(PathBuf, media::Edit)> = tracks.iter().map(|j| (j.src.clone(), j.edit.clone())).collect();
        let dest = ctx.dest(&tracks[0]);
        let name = ctx.name(&tracks[0], &a.fmt);
        let ids: Vec<u64> = tracks.iter().map(|j| j.id).collect();
        let prog = |p: f32| ids.iter().for_each(|id| ctx.send(Event::Progress(*id, p)));
        ctx.group(&tracks, || media::join_audio(&items, Some(&dest), a, &prog, &ctx.ctl, name.as_deref()));
        jobs.retain(|j| !(j.kind == Kind::Audio && j.fmt.is_empty()));
    }
    for job in &jobs {
        if ctx.ctl.cancelled() {
            ctx.finished(job.id, Status::Cancelled, None, "");
            continue;
        }
        ctx.send(Event::Started(job.id));
        let base = if job.kind == Kind::Video { v } else { a };
        let opts = opts_for(job, base, |o, f| {
            o.fmt = f.into();
            o.join = false;
        });
        let dest = ctx.dest(job);
        let name = ctx.name(job, &opts.fmt);
        let id = job.id;
        let r = media::convert_media(&job.src, job.kind == Kind::Audio, Some(&dest), &opts, &|p| ctx.send(Event::Progress(id, p)), &ctx.ctl, &job.edit, name.as_deref())
            .or_else(media_err);
        match r {
            Err(e) if e == "\u{0}cancelled" => ctx.finished(job.id, Status::Cancelled, None, ""),
            r => ctx.result(job, r),
        }
    }
}

/// "Converted 3 files · saved 2.1 MB · 1 failed"
pub fn summary(jobs: &[&Job]) -> String {
    let done: Vec<&&Job> = jobs.iter().filter(|j| j.status == Status::Done).collect();
    let failed = jobs.iter().filter(|j| j.status == Status::Failed).count();
    let skipped = jobs.iter().filter(|j| j.status == Status::Skipped).count();
    let mut outs: std::collections::HashMap<PathBuf, Vec<&Job>> = Default::default();
    for j in &done {
        if let Some(o) = &j.out {
            outs.entry(o.clone()).or_default().push(j);
        }
    }
    let mut saved: i64 = 0;
    for (o, js) in &outs {
        let out_size = std::fs::metadata(o).map(|m| m.len()).unwrap_or(0) as i64;
        let in_size: i64 = js.iter().map(|j| j.size as i64).sum();
        saved += in_size - out_size;
    }
    let mut parts = vec![format!("Converted {} file{}", done.len(), crate::formats::plural(done.len()))];
    if saved > 0 && !done.iter().any(|j| j.note.contains("Recycle")) {
        parts.push(format!("saved {}", crate::formats::human_size(saved as f64)));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    parts.join("  ·  ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_a_batch() {
        let dir = std::env::temp_dir().join(format!("fc-jobs-{}", fastrand::u32(..)));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        for i in 0..5 {
            let img = image::RgbImage::from_fn(200, 150, |x, y| image::Rgb([(x + i) as u8, y as u8, 99]));
            img.save(dir.join(format!("p{i}.png"))).unwrap();
        }
        let jobs = make_jobs(std::slice::from_ref(&dir));
        assert_eq!(jobs.len(), 5);
        let mut s = Settings::default();
        s.image.fmt = "jpg".into();
        s.general.keep_dates = false;
        let r = Runner::default();
        let rx = r.start(jobs, s, || {});
        let mut done = 0;
        for e in rx {
            match e {
                Event::Finished { status, .. } => {
                    assert_eq!(status, Status::Done);
                    done += 1;
                }
                Event::AllDone => break,
                _ => {}
            }
        }
        assert_eq!(done, 5);
        assert!(!r.busy());
        let _ = std::fs::remove_dir_all(dir);
    }
}
