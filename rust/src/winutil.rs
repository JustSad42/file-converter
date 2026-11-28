//! Small Windows integrations: file dates, Recycle Bin (and restoring from it), taskbar progress,
//! start with Windows, known folders, opening files and folders.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, SetFileTime, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    ITaskbarList3, SHFileOperationW, SHGetKnownFolderPath, TaskbarList, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_WANTNUKEWARNING,
    FOF_SILENT, FO_DELETE, KF_FLAG_DEFAULT, SHFILEOPSTRUCTW, TBPFLAG, TBPF_ERROR, TBPF_NOPROGRESS, TBPF_NORMAL,
};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------- file dates

fn to_filetime(t: std::time::SystemTime) -> FILETIME {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let v = d.as_nanos() as u64 / 100 + 116_444_736_000_000_000; // 1601 epoch, 100ns units
    FILETIME { dwLowDateTime: v as u32, dwHighDateTime: (v >> 32) as u32 }
}

/// Give dst the same created/modified dates as src (so photos stay in date order).
pub fn copy_file_dates(src: &Path, dst: &Path) {
    let Ok(m) = std::fs::metadata(src) else { return };
    if let (Ok(a), Ok(md)) = (m.accessed(), m.modified()) {
        let _ = filetime::set_file_times(dst, filetime::FileTime::from_system_time(a), filetime::FileTime::from_system_time(md));
    }
    let Ok(created) = m.created() else { return };
    unsafe {
        let w = wide_path(dst);
        if let Ok(h) = CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        ) {
            let ft = to_filetime(created);
            let _ = SetFileTime(h, Some(&ft), None, None);
            let _ = CloseHandle(h);
        }
    }
}

// ---------------------------------------------------------------- recycle bin

/// Move files to the Recycle Bin (recoverable). Returns true on success.
pub fn recycle(paths: &[PathBuf]) -> bool {
    let paths: Vec<PathBuf> = paths.iter().filter(|p| p.exists()).map(|p| std::path::absolute(p).unwrap_or(p.clone())).collect();
    if paths.is_empty() {
        return true;
    }
    let mut from: Vec<u16> = vec![];
    for p in &paths {
        from.extend(p.as_os_str().encode_wide());
        from.push(0);
    }
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        // NUKEWARNING: ask before a delete that can't be recycled (network or removable drive)
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

/// Put a recycled file back where it was (what Explorer's "Restore" does). True on success.
pub fn restore_from_recycle_bin(original: &Path) -> bool {
    if original.exists() {
        return false;
    }
    let want = original.to_string_lossy().to_lowercase();
    let drive: String = original.to_string_lossy().chars().take(2).collect();
    let bin = PathBuf::from(format!("{drive}\\$Recycle.Bin"));
    let mut best: Option<(i64, PathBuf)> = None;
    for user in std::fs::read_dir(&bin).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(user.path()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if !name.starts_with("$I") {
                continue;
            }
            let Ok(raw) = std::fs::read(f.path()) else { continue };
            if raw.len() < 28 {
                continue;
            }
            let version = i64::from_le_bytes(raw[0..8].try_into().unwrap());
            let deleted = i64::from_le_bytes(raw[16..24].try_into().unwrap());
            let path: String = if version == 2 {
                let n = i32::from_le_bytes(raw[24..28].try_into().unwrap()).max(0) as usize;
                let end = (28 + n * 2).min(raw.len());
                let u: Vec<u16> = raw[28..end].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&u).trim_end_matches('\0').to_string()
            } else {
                let end = (24 + 520).min(raw.len());
                let u: Vec<u16> = raw[24..end].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&u).split('\0').next().unwrap_or("").to_string()
            };
            if path.to_lowercase() == want && best.as_ref().is_none_or(|(d, _)| deleted > *d) {
                best = Some((deleted, f.path()));
            }
        }
    }
    let Some((_, info)) = best else { return false };
    let name = info.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let data = info.with_file_name(format!("$R{}", &name[2..]));
    if !data.exists() {
        return false;
    }
    if let Some(p) = original.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if std::fs::rename(&data, original).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(&info);
    true
}

/// Would `path` (of `size` bytes) really land in the Recycle Bin? Network shares, USB sticks, a Bin that's
/// turned off, or a file bigger than the Bin's limit would be deleted for good instead, so callers keep
/// those originals somewhere else.
pub fn recycle_bin_ok(path: &Path, size: u64) -> bool {
    use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeNameForVolumeMountPointW};
    let Ok(abs) = std::path::absolute(path) else { return false };
    let s = abs.to_string_lossy().into_owned();
    if s.starts_with("\\\\") {
        return false; // network path
    }
    let root: String = s.chars().take(3).collect(); // "D:\"
    if !root.ends_with(":\\") {
        return false;
    }
    let wroot = wide(&root);
    const DRIVE_FIXED: u32 = 3;
    if unsafe { GetDriveTypeW(PCWSTR(wroot.as_ptr())) } != DRIVE_FIXED {
        return false;
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer")
        .and_then(|k| k.get_value::<u32, _>("NoRecycleFiles"))
        .is_ok_and(|v| v == 1)
    {
        return false;
    }
    let mut vol = [0u16; 64];
    let ok = unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(wroot.as_ptr()), &mut vol) }.is_ok();
    let vol = String::from_utf16_lossy(&vol).trim_end_matches('\0').to_string();
    let guid = vol.find('{').and_then(|a| vol[a..].find('}').map(|b| vol[a..a + b + 1].to_string()));
    let mut max_mb: Option<u64> = None;
    if let (true, Some(g)) = (ok, guid) {
        if let Ok(k) = hkcu.open_subkey(format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{g}")) {
            if k.get_value::<u32, _>("NukeOnDelete").is_ok_and(|v| v == 1) {
                return false;
            }
            max_mb = k.get_value::<u32, _>("MaxCapacity").ok().map(u64::from);
        }
    }
    let max_bytes = match max_mb {
        Some(mb) => mb * 1024 * 1024,
        None => {
            // Windows' default limit is a share of the drive (about 5% on big drives)
            let mut total = 0u64;
            unsafe {
                let _ = GetDiskFreeSpaceExW(PCWSTR(wroot.as_ptr()), None, Some(&mut total), None);
            }
            total / 20
        }
    };
    size < max_bytes
}

/// Bytes free on the drive holding `path`.
pub fn free_space(path: &Path) -> u64 {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = if path.is_dir() { path.to_path_buf() } else { path.parent().map(Path::to_path_buf).unwrap_or_default() };
    let w = wide_path(&dir);
    let mut free = 0u64;
    unsafe {
        if GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None).is_err() {
            return u64::MAX;
        }
    }
    free
}

/// Seconds since the last keyboard or mouse input (any app).
pub fn idle_seconds() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut li).as_bool() {
            return 0;
        }
        (GetTickCount().wrapping_sub(li.dwTime) / 1000) as u64
    }
}

/// Is a game, full-screen video or presentation running?
pub fn fullscreen_busy() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
    unsafe { SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_BUSY || s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE) }
}

/// Below-normal CPU priority for this thread (same level as the archive's FFmpeg, so they share fairly).
pub fn below_normal_thread() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Lower this thread's CPU and disk priority (background work).
pub fn background_thread() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

// ---------------------------------------------------------------- taskbar progress

/// Green progress fill on the app's taskbar button.
pub struct TaskbarProgress {
    hwnd: HWND,
    list: Option<ITaskbarList3>,
}

impl TaskbarProgress {
    pub fn new(hwnd: isize) -> Self {
        let list = unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok().filter(|l| l.HrInit().is_ok())
        };
        Self { hwnd: HWND(hwnd as *mut _), list }
    }

    pub fn set(&self, done: f64, total: f64) {
        if let Some(l) = &self.list {
            unsafe {
                let _ = l.SetProgressState(self.hwnd, TBPF_NORMAL);
                let _ = l.SetProgressValue(self.hwnd, (done * 1000.0) as u64, ((total * 1000.0) as u64).max(1));
            }
        }
    }

    fn state(&self, f: TBPFLAG) {
        if let Some(l) = &self.list {
            unsafe {
                let _ = l.SetProgressState(self.hwnd, f);
            }
        }
    }

    pub fn error(&self) {
        self.state(TBPF_ERROR);
    }

    pub fn clear(&self) {
        self.state(TBPF_NOPROGRESS);
    }
}

// ---------------------------------------------------------------- start with Windows

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "FileConverter";

/// Register (or with None, remove) a command to run at sign-in.
pub fn set_startup(command: Option<&str>) -> std::io::Result<()> {
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
    match command {
        Some(c) => k.set_value(RUN_NAME, &c.to_string()),
        None => match k.delete_value(RUN_NAME) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

pub fn startup_enabled() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|k| k.get_value::<String, _>(RUN_NAME))
        .is_ok()
}

#[allow(dead_code)]
fn _unused() -> u32 {
    KEY_SET_VALUE
}

// ---------------------------------------------------------------- folders, opening things

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The user's Pictures folder (respects OneDrive / moved folders).
pub fn pictures_folder() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures)
        .unwrap_or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Pictures"))
}

/// Select the file in an Explorer window.
pub fn reveal(path: &Path) {
    if path.exists() {
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
    }
}

pub fn open_path(path: &Path) {
    if path.exists() {
        unsafe {
            let w = wide_path(path);
            let verb = wide("open");
            windows::Win32::UI::Shell::ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            );
        }
    }
}

pub fn open_folder(path: &Path) {
    if path.is_dir() {
        open_path(path);
    } else if let Some(p) = path.parent() {
        open_path(p);
    }
}

/// Is Windows using a light app theme?
pub fn light_theme() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme"))
        .map(|v| v != 0)
        .unwrap_or(false)
}

pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("FileConverter.exe"))
}

/// A command string for the registry: the exe in quotes, then `args` (already quoted where needed).
pub fn command_line(args: &str) -> String {
    let exe = format!("\"{}\"", exe_path().display());
    if args.is_empty() {
        exe
    } else {
        format!("{exe} {args}")
    }
}

/// Start another copy of this app (e.g. the full window from the quick window).
pub fn spawn_self(args: &[String]) {
    let _ = std::process::Command::new(exe_path()).args(args).spawn();
}

pub fn user_name() -> String {
    let u = std::env::var("USERNAME").unwrap_or_default();
    let u: String = u.chars().filter(|c| c.is_alphanumeric()).collect();
    if u.is_empty() {
        "user".into()
    } else {
        u
    }
}
