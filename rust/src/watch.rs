//! Watch folder: convert new files that appear in a folder, automatically (into a "Converted" subfolder).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::formats::{kind_of, plural};
use crate::jobs::{make_jobs, Event, Runner, Status};
use crate::settings::Settings;

pub const OUT_SUBFOLDER: &str = "Converted";

type Notify = Arc<dyn Fn(String, String) + Send + Sync>;

#[derive(Clone)]
pub struct WatchService {
    folder: Arc<Mutex<Option<PathBuf>>>,
    paused: Arc<AtomicBool>,
    generation: Arc<AtomicU64>, // bumps on every (re)configure, so an old polling thread stops
    notify: Notify,
}

impl WatchService {
    pub fn new(notify: impl Fn(String, String) + Send + Sync + 'static) -> Self {
        Self {
            folder: Default::default(),
            paused: Default::default(),
            generation: Default::default(),
            notify: Arc::new(notify),
        }
    }

    pub fn folder(&self) -> Option<PathBuf> {
        self.folder.lock().ok().and_then(|f| f.clone())
    }

    pub fn active(&self) -> bool {
        self.folder().is_some()
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut f) = self.folder.lock() {
            *f = None;
        }
    }

    /// (Re)start from the saved settings.
    pub fn configure(&self) {
        self.stop();
        let w = Settings::load().watch;
        let folder = PathBuf::from(&w.folder);
        if !(w.enabled && !w.folder.is_empty() && folder.is_dir()) {
            return;
        }
        if let Ok(mut f) = self.folder.lock() {
            *f = Some(folder.clone());
        }
        let gen = self.generation.load(Ordering::SeqCst);
        let me = self.clone();
        std::thread::spawn(move || me.run(folder, w.preset, gen));
    }

    fn list(folder: &PathBuf) -> Vec<PathBuf> {
        std::fs::read_dir(folder)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && kind_of(p).is_some())
                    .filter(|p| !p.file_name().map(|n| n.to_string_lossy().starts_with(['~', '.'])).unwrap_or(true))
                    .filter(|p| !p.to_string_lossy().contains(".converting."))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn run(&self, folder: PathBuf, preset: String, gen: u64) {
        // only files that appear from now on are converted
        let mut known: HashSet<PathBuf> = Self::list(&folder).into_iter().collect();
        let mut pending: HashMap<PathBuf, u64> = HashMap::new();
        let runner = Runner::default();
        while self.generation.load(Ordering::SeqCst) == gen {
            std::thread::sleep(Duration::from_millis(1500));
            if self.paused() {
                continue;
            }
            let mut ready = vec![];
            for p in Self::list(&folder) {
                if known.contains(&p) {
                    continue;
                }
                let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                if size > 0 && pending.get(&p) == Some(&size) {
                    // size stopped changing: done downloading/copying
                    pending.remove(&p);
                    known.insert(p.clone());
                    ready.push(p);
                } else {
                    pending.insert(p, size);
                }
            }
            if ready.is_empty() {
                continue;
            }
            let mut s = Settings::load();
            if s.presets.contains_key(&preset) {
                s = s.with_preset(&preset);
            }
            let out = folder.join(OUT_SUBFOLDER);
            let _ = std::fs::create_dir_all(&out);
            s.out_dir = out.to_string_lossy().into_owned();
            s.image.combine_pdf = false;
            s.video.join = false;
            s.audio.join = false;
            let jobs = make_jobs(&ready);
            if jobs.is_empty() {
                continue;
            }
            let (mut done, mut failed) = (0, 0);
            for e in runner.start(jobs, s, || {}) {
                match e {
                    Event::Finished { status: Status::Done, .. } => done += 1,
                    Event::Finished { status: Status::Failed, .. } => failed += 1,
                    Event::AllDone => break,
                    _ => {}
                }
            }
            // our own outputs land in the subfolder, so they never show up here
            if done + failed > 0 {
                let mut msg = format!("Converted {done} new file{} into “{OUT_SUBFOLDER}”", plural(done));
                if failed > 0 {
                    msg.push_str(&format!(" ({failed} failed)"));
                }
                let name = crate::formats::file_name(&folder);
                (self.notify)(format!("Watch folder: {name}"), msg);
            }
        }
    }
}
