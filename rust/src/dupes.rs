//! Duplicate finder for archive folders: finds files with exactly the same contents (whatever their names)
//! and moves the extra copies to the Recycle Bin, or to the "_Originals (File Converter)" folder on drives
//! without one. "Undo last run" in the Archive window brings them back.
//!
//! Files are grouped by size, then by a hash of their first and last 64 KB, then by a SHA-256 of the
//! whole file, so only real candidates are read in full. Hard links (one file under two names) don't count.
//!
//! "Similar photos" finds near-duplicates instead (burst shots, resized or re-saved copies): each photo gets a
//! perceptual fingerprint (a 64-bit DCT hash of a small grey copy), photos whose fingerprints differ in only a
//! few bits are grouped, and the best of each group (most pixels, then sharpest, then biggest) is kept.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::archive::{self, Journal, JournalEntry};
use crate::winutil;

/// Smaller files aren't worth the bother (icons, tiny text files).
pub const MIN_SIZE: u64 = 16 * 1024;
const PART: u64 = 64 * 1024;

/// What the similar-photo finder learned about a picture.
#[derive(Clone, Debug)]
pub struct PhotoInfo {
    pub width: u32,
    pub height: u32,
    /// how much fine detail it has (higher = sharper)
    pub sharpness: f64,
    pub thumb: Option<Arc<image::RgbaImage>>,
}

#[derive(Clone, Debug)]
pub struct DupFile {
    pub path: PathBuf,
    pub root: PathBuf,
    pub mtime: i64,
    pub size: u64,
    pub photo: Option<PhotoInfo>,
}

#[derive(Clone, Debug)]
pub struct DupGroup {
    pub size: u64,
    pub files: Vec<DupFile>,
    /// which files stay (at least one)
    pub keep: Vec<bool>,
}

impl DupGroup {
    pub fn extra_bytes(&self) -> u64 {
        self.files.iter().zip(&self.keep).filter(|(_, k)| !**k).map(|(f, _)| f.size).sum()
    }

    pub fn extra_files(&self) -> usize {
        self.keep.iter().filter(|k| !**k).count()
    }

    /// the one the finder picked as the best
    pub fn best(&self) -> usize {
        self.keep.iter().position(|k| *k).unwrap_or(0)
    }
}

fn keep_only(n: usize, i: usize) -> Vec<bool> {
    (0..n).map(|x| x == i).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DupPhase {
    Idle,
    Scanning,
    Ready,
    Removing,
    Done,
}

#[derive(Clone)]
pub struct DupState {
    pub phase: DupPhase,
    pub files_seen: usize,
    pub to_hash: u64,
    pub hashed: u64,
    pub groups: Vec<DupGroup>,
    pub removed: usize,
    pub freed: u64,
    pub binned: usize,
    pub aside: usize,
    pub problems: Vec<String>,
    pub stopped: bool,
    /// looking for similar photos rather than exact copies
    pub similar: bool,
}

impl Default for DupState {
    fn default() -> Self {
        Self { phase: DupPhase::Idle, files_seen: 0, to_hash: 0, hashed: 0, groups: vec![], removed: 0, freed: 0, binned: 0, aside: 0, problems: vec![], stopped: false, similar: false }
    }
}

impl DupState {
    pub fn extra_files(&self) -> usize {
        self.groups.iter().map(DupGroup::extra_files).sum()
    }

    pub fn extra_bytes(&self) -> u64 {
        self.groups.iter().map(DupGroup::extra_bytes).sum()
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, DupPhase::Scanning | DupPhase::Removing)
    }
}

/// The copy to keep by default: the oldest, then the one with the shortest path ("x.jpg" over
/// "x (1).jpg" or "Copy of x.jpg"), then alphabetical.
pub fn default_keep(files: &[DupFile]) -> usize {
    (0..files.len())
        .min_by(|&a, &b| {
            let (x, y) = (&files[a], &files[b]);
            x.mtime.cmp(&y.mtime).then(x.path.as_os_str().len().cmp(&y.path.as_os_str().len())).then(x.path.cmp(&y.path))
        })
        .unwrap_or(0)
}

fn hex(d: impl AsRef<[u8]>) -> String {
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash of the first and last 64 KB (the whole file when it's small).
fn partial_hash(p: &Path, size: u64) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; PART.min(size) as usize];
    f.read_exact(&mut buf).ok()?;
    h.update(&buf);
    if size > PART * 2 {
        f.seek(SeekFrom::End(-(PART as i64))).ok()?;
        f.read_exact(&mut buf).ok()?;
        h.update(&buf);
    } else if size > PART {
        let mut rest = vec![];
        f.read_to_end(&mut rest).ok()?;
        h.update(&rest);
    }
    Some(hex(h.finalize()))
}

fn full_hash(p: &Path, progress: &AtomicU64, stop: &AtomicBool) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        progress.fetch_add(n as u64, Ordering::Relaxed);
    }
    Some(hex(h.finalize()))
}

/// (volume, file index): equal for hard links to the same file.
fn file_id(p: &Path) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let f = std::fs::File::open(p).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }.ok()?;
    Some((info.dwVolumeSerialNumber, ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64))
}

/// Run `f` over `items` on a few threads (disk-bound work), collecting the results.
fn parallel<T: Sync, R: Send>(items: &[T], threads: usize, stop: &AtomicBool, f: impl Fn(&T) -> Option<R> + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out = Mutex::new(vec![]);
    std::thread::scope(|sc| {
        for _ in 0..threads.min(items.len()).max(1) {
            sc.spawn(|| {
                winutil::background_thread();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Some(it) = items.get(next.fetch_add(1, Ordering::SeqCst)) else { break };
                    if let Some(r) = f(it) {
                        if let Ok(mut o) = out.lock() {
                            o.push(r);
                        }
                    }
                }
            });
        }
    });
    out.into_inner().unwrap_or_default()
}

/// Find groups of identical files under `roots`, biggest saving first.
pub fn find(roots: &[PathBuf], state: &Mutex<DupState>, stop: &AtomicBool, notify: &(dyn Fn() + Sync)) -> Vec<DupGroup> {
    let mut by_size: HashMap<u64, Vec<DupFile>> = HashMap::new();
    let mut seen = 0;
    for root in roots {
        let mut files = vec![];
        archive::walk(root, &mut files, stop);
        for (path, m) in files {
            seen += 1;
            if m.len() < MIN_SIZE || archive::is_tmp(&path) || archive::online_only(&m) {
                continue;
            }
            by_size.entry(m.len()).or_default().push(DupFile { path, root: root.clone(), mtime: archive::mtime(&m), size: m.len(), photo: None });
        }
        if let Ok(mut s) = state.lock() {
            s.files_seen = seen;
        }
        notify();
    }
    // the same file reached through two overlapping roots counts once
    for v in by_size.values_mut() {
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v.dedup_by(|a, b| a.path.to_string_lossy().eq_ignore_ascii_case(&b.path.to_string_lossy()));
    }
    let same_size: Vec<(u64, DupFile)> = by_size.into_iter().filter(|(_, v)| v.len() > 1).flat_map(|(s, v)| v.into_iter().map(move |f| (s, f))).collect();

    // 1) first + last 64 KB
    let parts = parallel(&same_size, 4, stop, |(size, f)| partial_hash(&f.path, *size).map(|h| ((*size, h), f.clone())));
    let mut by_part: HashMap<(u64, String), Vec<DupFile>> = HashMap::new();
    for (k, f) in parts {
        by_part.entry(k).or_default().push(f);
    }
    let candidates: Vec<(u64, DupFile)> = by_part.into_iter().filter(|(_, v)| v.len() > 1).flat_map(|((s, _), v)| v.into_iter().map(move |f| (s, f))).collect();

    // 2) whole file (small ones were already hashed in full)
    if let Ok(mut s) = state.lock() {
        s.to_hash = candidates.iter().filter(|(size, _)| *size > PART * 2).map(|(size, _)| size).sum();
    }
    notify();
    let hashed = AtomicU64::new(0);
    let ticker = AtomicUsize::new(0);
    let full = parallel(&candidates, 2, stop, |(size, f)| {
        let h = if *size > PART * 2 { full_hash(&f.path, &hashed, stop)? } else { partial_hash(&f.path, *size)? };
        if ticker.fetch_add(1, Ordering::Relaxed).is_multiple_of(8) {
            if let Ok(mut s) = state.lock() {
                s.hashed = hashed.load(Ordering::Relaxed);
            }
            notify();
        }
        Some(((*size, h), f.clone()))
    });
    let mut by_hash: HashMap<(u64, String), Vec<DupFile>> = HashMap::new();
    for (k, f) in full {
        by_hash.entry(k).or_default().push(f);
    }
    let mut groups: Vec<DupGroup> = by_hash
        .into_iter()
        .filter_map(|((size, _), mut files)| {
            // hard links are one file with two names: removing one frees nothing
            let mut ids = std::collections::HashSet::new();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            files.retain(|f| file_id(&f.path).is_none_or(|id| ids.insert(id)));
            (files.len() > 1).then(|| DupGroup { size, keep: keep_only(files.len(), default_keep(&files)), files })
        })
        .collect();
    groups.sort_by(|a, b| b.extra_bytes().cmp(&a.extra_bytes()).then(a.files[0].path.cmp(&b.files[0].path)));
    groups
}

// ----------------------------------------------------------------------- similar photos

pub const PHOTO_EXT: &[&str] = &["jpg", "jpeg", "jfif", "png", "heic", "heif", "webp", "tif", "tiff", "bmp", "avif"];
/// fingerprints this close (out of 64 bits) count as the same picture
pub const SIMILAR_BITS: u32 = 8;

/// 64-bit perceptual hash: DCT of a 32x32 grey copy, the 8x8 lowest frequencies (minus the average)
/// compared with their median. Survives resizing, re-saving and small edits.
pub fn phash(gray32: &[f32]) -> u64 {
    use std::f32::consts::PI;
    let c = |u: usize, x: usize| ((2 * x + 1) as f32 * u as f32 * PI / 64.0).cos();
    let mut rows = [[0f32; 32]; 8]; // rows[u][y] = sum over x
    for (u, row) in rows.iter_mut().enumerate() {
        for (y, cell) in row.iter_mut().enumerate() {
            *cell = (0..32).map(|x| gray32[y * 32 + x] * c(u, x)).sum();
        }
    }
    let mut coef = [0f32; 64];
    for u in 0..8 {
        for v in 0..8 {
            coef[v * 8 + u] = (0..32).map(|y| rows[u][y] * c(v, y)).sum();
        }
    }
    let mut ac: Vec<f32> = coef[1..].to_vec();
    ac.sort_by(|a, b| a.total_cmp(b));
    let median = ac[ac.len() / 2];
    coef.iter().enumerate().skip(1).fold(0u64, |h, (i, v)| if *v > median { h | 1 << i } else { h })
}

/// Grey 32x32 copy and a sharpness score (variance of the Laplacian) from a small picture.
fn fingerprint(img: &image::RgbaImage) -> (u64, f64) {
    let gray = image::DynamicImage::ImageRgba8(img.clone()).to_luma8();
    let small = image::imageops::resize(&gray, 32, 32, image::imageops::FilterType::Triangle);
    let px: Vec<f32> = small.pixels().map(|p| p.0[0] as f32).collect();
    let (w, h) = gray.dimensions();
    let (mut sum, mut sq, mut n) = (0f64, 0f64, 0f64);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let g = |dx: i32, dy: i32| gray.get_pixel((x as i32 + dx) as u32, (y as i32 + dy) as u32).0[0] as f64;
            let l = 4.0 * g(0, 0) - g(-1, 0) - g(1, 0) - g(0, -1) - g(0, 1);
            sum += l;
            sq += l * l;
            n += 1.0;
        }
    }
    let var = if n > 0.0 { sq / n - (sum / n).powi(2) } else { 0.0 };
    (phash(&px), var)
}

fn small_picture(p: &Path, max: u32) -> Option<(image::RgbaImage, u32, u32)> {
    crate::wic::decode_scaled(p, max).ok().or_else(|| {
        // pictures Windows can't read: decode in full and shrink
        let img = image::open(p).ok()?;
        let (w, h) = (img.width(), img.height());
        Some((img.thumbnail(max, max).to_rgba8(), w, h))
    })
}

/// Best of a group: most pixels, then sharpest, then biggest file.
pub fn best_photo(files: &[DupFile]) -> usize {
    let key = |f: &DupFile| f.photo.as_ref().map(|p| (p.width as u64 * p.height as u64, p.sharpness)).unwrap_or((0, 0.0));
    (0..files.len())
        .max_by(|&a, &b| {
            let ((pa, sa), (pb, sb)) = (key(&files[a]), key(&files[b]));
            pa.cmp(&pb).then(sa.total_cmp(&sb)).then(files[a].size.cmp(&files[b].size)).then(files[b].path.cmp(&files[a].path))
        })
        .unwrap_or(0)
}

/// Group photos whose fingerprints are within SIMILAR_BITS. Each group forms around one photo (no chains
/// of "a bit like the previous one"), and pictures of clearly different shape never match.
pub fn cluster(prints: &[(u64, f32)]) -> Vec<Vec<usize>> {
    let mut taken = vec![false; prints.len()];
    let mut groups = vec![];
    for i in 0..prints.len() {
        if taken[i] {
            continue;
        }
        let (hi, ai) = prints[i];
        let members: Vec<usize> = (i..prints.len())
            .filter(|&j| !taken[j] && (j == i || ((hi ^ prints[j].0).count_ones() <= SIMILAR_BITS && (ai / prints[j].1 - 1.0).abs() < 0.08)))
            .collect();
        if members.len() > 1 {
            for &j in &members {
                taken[j] = true;
            }
            groups.push(members);
        }
    }
    groups
}

/// Find groups of similar photos under `roots`, biggest saving first.
pub fn find_similar(roots: &[PathBuf], state: &Mutex<DupState>, stop: &AtomicBool, notify: &(dyn Fn() + Sync)) -> Vec<DupGroup> {
    let mut files = vec![];
    let mut seen = 0;
    for root in roots {
        let mut all = vec![];
        archive::walk(root, &mut all, stop);
        for (path, m) in all {
            seen += 1;
            let ext = crate::formats::ext_lower(&path);
            if m.len() < 32 * 1024 || !PHOTO_EXT.contains(&ext.as_str()) || archive::is_tmp(&path) || archive::online_only(&m) {
                continue;
            }
            files.push(DupFile { path, root: root.clone(), mtime: archive::mtime(&m), size: m.len(), photo: None });
        }
    }
    files.sort_by(|a, b| a.mtime.cmp(&b.mtime).then(a.path.cmp(&b.path))); // bursts sit next to each other
    files.dedup_by(|a, b| a.path.to_string_lossy().eq_ignore_ascii_case(&b.path.to_string_lossy()));
    if let Ok(mut s) = state.lock() {
        s.files_seen = seen;
        s.to_hash = files.len() as u64;
    }
    notify();
    let done = AtomicU64::new(0);
    let idx: Vec<usize> = (0..files.len()).collect();
    let mut prints: Vec<(usize, u64, f64, u32, u32)> = parallel(&idx, 6, stop, |&i| {
        let r = small_picture(&files[i].path, 256).map(|(img, w, h)| {
            let (hash, sharp) = fingerprint(&img);
            (i, hash, sharp, w, h)
        });
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(16) {
            if let Ok(mut s) = state.lock() {
                s.hashed = n;
            }
            notify();
        }
        r
    });
    prints.sort_by_key(|p| p.0);
    for (i, _, sharp, w, h) in &prints {
        files[*i].photo = Some(PhotoInfo { width: *w, height: *h, sharpness: *sharp, thumb: None });
    }
    let keyed: Vec<(u64, f32)> = prints.iter().map(|(_, hash, _, w, h)| (*hash, *w as f32 / (*h).max(1) as f32)).collect();
    let mut groups: Vec<DupGroup> = cluster(&keyed)
        .into_iter()
        .map(|members| {
            let gf: Vec<DupFile> = members.iter().map(|&m| files[prints[m].0].clone()).collect();
            let best = best_photo(&gf);
            DupGroup { size: gf.iter().map(|f| f.size).max().unwrap_or(0), keep: keep_only(gf.len(), best), files: gf }
        })
        .collect();
    groups.sort_by(|a, b| b.extra_bytes().cmp(&a.extra_bytes()));
    // thumbnails for the groups that will be shown
    let shown: Vec<(usize, usize)> = groups.iter().enumerate().take(300).flat_map(|(g, grp)| (0..grp.files.len()).map(move |f| (g, f))).collect();
    let thumbs = parallel(&shown, 6, stop, |&(g, f)| small_picture(&groups[g].files[f].path, 220).map(|(img, _, _)| (g, f, Arc::new(img))));
    for (g, f, t) in thumbs {
        if let Some(p) = groups[g].files[f].photo.as_mut() {
            p.thumb = Some(t);
        }
    }
    groups
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// The duplicate finder as a background service the Archive window drives.
#[derive(Clone)]
pub struct Dupes {
    state: Arc<Mutex<DupState>>,
    stop: Arc<AtomicBool>,
    notify: Notify,
}

impl Dupes {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self { state: Default::default(), stop: Default::default(), notify: Arc::new(notify) }
    }

    pub fn snapshot(&self) -> DupState {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// `similar`: look for similar photos instead of exact copies.
    pub fn scan(&self, roots: Vec<PathBuf>, similar: bool) {
        {
            let Ok(mut s) = self.state.lock() else { return };
            if s.busy() {
                return;
            }
            *s = DupState { phase: DupPhase::Scanning, similar, ..Default::default() };
        }
        self.stop.store(false, Ordering::SeqCst);
        let me = self.clone();
        std::thread::spawn(move || {
            winutil::background_thread();
            let notify = me.notify.clone();
            let groups = if similar { find_similar(&roots, &me.state, &me.stop, &move || notify()) } else { find(&roots, &me.state, &me.stop, &move || notify()) };
            let stopped = me.stop.load(Ordering::SeqCst);
            if let Ok(mut s) = me.state.lock() {
                s.groups = groups;
                s.phase = if stopped { DupPhase::Idle } else { DupPhase::Ready };
            }
            (me.notify)();
        });
    }

    /// Keep just this copy (exact duplicates).
    pub fn set_keep(&self, group: usize, keep: usize) {
        if let Ok(mut s) = self.state.lock() {
            if let Some(g) = s.groups.get_mut(group) {
                if keep < g.files.len() {
                    g.keep = keep_only(g.files.len(), keep);
                }
            }
        }
    }

    /// Keep or don't keep one photo (similar photos); the last kept one can't be unticked.
    pub fn toggle_keep(&self, group: usize, file: usize) {
        if let Ok(mut s) = self.state.lock() {
            if let Some(g) = s.groups.get_mut(group) {
                if file < g.keep.len() && (!g.keep[file] || g.keep.iter().filter(|k| **k).count() > 1) {
                    g.keep[file] = !g.keep[file];
                }
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        if let Ok(mut s) = self.state.lock() {
            if !s.busy() {
                *s = DupState::default();
            }
        }
    }

    /// Move every copy except the chosen one out of the way.
    pub fn remove(&self) {
        let groups = {
            let Ok(mut s) = self.state.lock() else { return };
            if s.phase != DupPhase::Ready {
                return;
            }
            s.phase = DupPhase::Removing;
            s.groups.clone()
        };
        self.stop.store(false, Ordering::SeqCst);
        let me = self.clone();
        std::thread::spawn(move || {
            let kind = if me.snapshot().similar { "similar" } else { "duplicates" };
            let id = format!("{} {kind}", chrono::Local::now().format("%Y-%m-%d %H%M%S"));
            let mut journal = Journal { id, entries: vec![], kind: kind.into(), saved: None };
            for g in &groups {
                if me.stop.load(Ordering::SeqCst) {
                    break;
                }
                let unchanged = |f: &DupFile| std::fs::metadata(&f.path).map(|m| m.len()).ok() == Some(f.size);
                let kept: Vec<&DupFile> = g.files.iter().zip(&g.keep).filter(|(_, k)| **k).map(|(f, _)| f).collect();
                if kept.is_empty() || !kept.iter().all(|f| unchanged(f)) {
                    me.problem(format!("{} changed or is gone, so the others were left alone", kept.first().map(|f| f.path.display().to_string()).unwrap_or_default()));
                    continue;
                }
                for (i, f) in g.files.iter().enumerate() {
                    if g.keep[i] {
                        continue;
                    }
                    if !unchanged(f) {
                        me.problem(format!("{} changed or is gone, left alone", f.path.display()));
                        continue;
                    }
                    match archive::dispose(&f.path, &f.root, f.size) {
                        Ok((bin, moved_to)) => {
                            journal.entries.push(JournalEntry {
                                original: f.path.to_string_lossy().into_owned(),
                                result: String::new(),
                                bin,
                                moved_to: moved_to.map(|m| m.to_string_lossy().into_owned()),
                            });
                            archive::save_journal(&journal);
                            if let Ok(mut s) = me.state.lock() {
                                s.removed += 1;
                                s.freed += f.size;
                                if bin {
                                    s.binned += 1;
                                } else {
                                    s.aside += 1;
                                }
                            }
                        }
                        Err(e) => me.problem(format!("{}: {e}", f.path.display())),
                    }
                }
                (me.notify)();
            }
            if let Ok(mut s) = me.state.lock() {
                s.phase = DupPhase::Done;
                s.stopped = me.stop.load(Ordering::SeqCst);
                if !journal.entries.is_empty() {
                    journal.saved = Some(s.freed);
                    archive::save_journal(&journal);
                }
            }
            (me.notify)();
        });
    }

    fn problem(&self, p: String) {
        if let Ok(mut s) = self.state.lock() {
            s.problems.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(w: u32, h: u32, shift: u32, blur: bool) -> image::RgbaImage {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            let (fx, fy) = ((x * 400 / w + shift) as f32, (y * 300 / h) as f32);
            let v = ((fx / 23.0).sin() * 60.0 + (fy / 17.0).cos() * 60.0 + (fx * fy / 5000.0).sin() * 50.0 + 128.0) as u8;
            image::Rgba([v, v / 2 + 40, 255 - v, 255])
        });
        if blur {
            image::imageops::blur(&img, 2.5)
        } else {
            img
        }
    }

    #[test]
    fn similar_photos_cluster() {
        let a = fingerprint(&photo(256, 192, 0, false));
        let resized = fingerprint(&image::imageops::resize(&photo(256, 192, 0, false), 128, 96, image::imageops::FilterType::Triangle));
        let burst = fingerprint(&photo(256, 192, 3, true));
        let other = fingerprint(&image::RgbaImage::from_fn(256, 192, |x, y| image::Rgba([(x * y % 255) as u8, (x / 2) as u8, (y * 3 % 255) as u8, 255])));
        let d = |x: u64, y: u64| (x ^ y).count_ones();
        println!("resized {} burst {} other {}", d(a.0, resized.0), d(a.0, burst.0), d(a.0, other.0));
        assert!(d(a.0, resized.0) <= SIMILAR_BITS);
        assert!(d(a.0, burst.0) <= SIMILAR_BITS);
        assert!(d(a.0, other.0) > SIMILAR_BITS * 2);
        assert!(a.1 > burst.1, "the blurred burst shot is less sharp");
        let groups = cluster(&[(a.0, 1.33), (other.0, 1.33), (resized.0, 1.33), (burst.0, 1.33), (a.0, 0.75)]);
        assert_eq!(groups, vec![vec![0, 2, 3]], "the portrait-shaped one doesn't match");
    }

    #[test]
    fn keeper() {
        let f = |p: &str, t: i64| DupFile { path: p.into(), root: "D:\\".into(), mtime: t, size: 1, photo: None };
        assert_eq!(default_keep(&[f("D:\\a\\x (1).jpg", 5), f("D:\\a\\x.jpg", 5)]), 1, "shortest name");
        assert_eq!(default_keep(&[f("D:\\a\\x.jpg", 9), f("D:\\b\\long name.jpg", 5)]), 1, "oldest first");
    }

    #[test]
    fn finds_and_undoes() {
        let dir = std::env::temp_dir().join(format!("fc-dupes-{}", fastrand::u32(..)));
        let root = dir.join("Archive");
        std::fs::create_dir_all(root.join("2019")).unwrap();
        std::fs::create_dir_all(root.join("backup")).unwrap();
        std::env::set_var("FILECONVERTER_CONFIG_DIR", dir.join("config"));
        std::env::set_var("FILECONVERTER_ARCHIVE_NO_BIN", "1");
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut same_ends = big.clone();
        same_ends[150_000] ^= 1; // same size, same first/last 64 KB, different middle
        std::fs::write(root.join("2019").join("photo.jpg"), &big).unwrap();
        std::fs::write(root.join("backup").join("photo (1).jpg"), &big).unwrap();
        std::fs::write(root.join("backup").join("IMG_9.jpg"), &big).unwrap();
        std::fs::write(root.join("backup").join("not the same.jpg"), &same_ends).unwrap();
        std::fs::write(root.join("small.txt"), b"tiny").unwrap();
        std::fs::write(root.join("small copy.txt"), b"tiny").unwrap();
        std::fs::hard_link(root.join("2019").join("photo.jpg"), root.join("hardlink.jpg")).unwrap();

        let d = Dupes::new(|| {});
        d.scan(vec![root.clone()], false);
        let wait = |p: DupPhase| {
            for _ in 0..200 {
                if d.snapshot().phase == p {
                    return d.snapshot();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("timed out");
        };
        let s = wait(DupPhase::Ready);
        assert_eq!(s.groups.len(), 1, "{:?}", s.groups);
        let g = &s.groups[0];
        assert_eq!(g.files.len(), 3, "hard link counted once, near-copy excluded: {:?}", g.files);
        d.remove();
        let s = wait(DupPhase::Done);
        assert_eq!(s.removed, 2, "{:?}", s.problems);
        assert_eq!(s.freed, 600_000);
        let left: Vec<_> = ["2019/photo.jpg", "backup/photo (1).jpg", "backup/IMG_9.jpg", "hardlink.jpg"].iter().filter(|p| root.join(p).exists()).collect();
        assert_eq!(left.len(), 2, "keeper + its hard link stay: {left:?}");
        assert!(root.join("backup/not the same.jpg").exists());
        assert_eq!(archive::history()[0].kind, "duplicates");
        let (n, _, dup) = archive::undo_summary().unwrap();
        assert!(dup && n == 2);
        let (restored, problems) = archive::undo_last();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(restored, 2);
        assert!(root.join("backup/photo (1).jpg").exists() && root.join("backup/IMG_9.jpg").exists() && root.join("2019/photo.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
