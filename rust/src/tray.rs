//! Tray icon (with menu and Windows notifications) and the system-wide clipboard hotkey.
//! Both live on a small hidden window on the UI thread; its messages are pumped by the window's event loop.

use std::sync::{Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::winutil::wide;

pub const WM_TRAY: u32 = WM_APP + 1;
const HOTKEY_ID: i32 = 0xC0FE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Menu(u32),
    Hotkey,
}

#[derive(Clone)]
pub struct MenuItem {
    pub id: u32,
    pub label: String,
    pub checked: bool,
    pub separator_before: bool,
}

type Handler = Box<dyn Fn(TrayEvent) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();
static MENU: Mutex<Vec<MenuItem>> = Mutex::new(Vec::new());
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
static ICON_DATA: Mutex<Option<(isize, String)>> = Mutex::new(None); // hwnd, tooltip (to re-add after Explorer restarts)

#[derive(Clone, Copy)]
pub struct Tray {
    hwnd: isize,
}

unsafe impl Send for Tray {}
unsafe impl Sync for Tray {}

fn copy_into(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn app_icon(small: bool) -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        let size = if small { GetSystemMetrics(SM_CXSMICON) } else { GetSystemMetrics(SM_CXICON) };
        // the app icon is resource ID 1 (build.rs: winresource set_icon); MAKEINTRESOURCE(1)
        LoadImageW(Some(module.into()), PCWSTR(1 as *const u16), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod icon_tests {
    #[test]
    fn app_icon_is_found() {
        use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};
        let generic = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap() };
        let ours = super::app_icon(true);
        assert!(!ours.is_invalid(), "no icon");
        assert_ne!(ours.0, generic.0, "fell back to the generic Windows icon");
    }
}

fn base_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() }
}

fn add_icon(hwnd: HWND, tip: &str) {
    let mut d = base_data(hwnd);
    d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = app_icon(true);
    copy_into(&mut d.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
    }
}

fn emit(e: TrayEvent) {
    if let Some(h) = HANDLER.get() {
        h(e);
    }
}

fn show_menu(hwnd: HWND) {
    let items = MENU.lock().map(|m| m.clone()).unwrap_or_default();
    if items.is_empty() {
        return;
    }
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for it in &items {
            if it.separator_before {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            let label = wide(&it.label);
            let flags = MF_STRING | if it.checked { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(menu, flags, it.id as usize, PCWSTR(label.as_ptr()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if cmd.0 != 0 {
            emit(TrayEvent::Menu(cmd.0 as u32));
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TRAY {
        let event = (lp.0 & 0xFFFF) as u32;
        match event {
            x if x == WM_LBUTTONUP || x == NIN_SELECT || x == WM_LBUTTONDBLCLK || x == NIN_BALLOONUSERCLICK => emit(TrayEvent::Open),
            x if x == WM_CONTEXTMENU || x == WM_RBUTTONUP => show_menu(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }
    if msg == WM_HOTKEY && wp.0 as i32 == HOTKEY_ID {
        emit(TrayEvent::Hotkey);
        return LRESULT(0);
    }
    if Some(&msg) == TASKBAR_CREATED.get() {
        if let Ok(g) = ICON_DATA.lock() {
            if let Some((h, tip)) = g.as_ref() {
                add_icon(HWND(*h as *mut _), tip);
            }
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

impl Tray {
    /// Create the hidden window. `icon`: also show the tray icon. Call on the UI thread.
    pub fn new(tooltip: &str, icon: bool, on_event: impl Fn(TrayEvent) + Send + Sync + 'static) -> Option<Tray> {
        let _ = HANDLER.set(Box::new(on_event));
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let class = wide("FileConverterTrayWindow");
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: module.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
            RegisterClassW(&wc);
            let title = wide("File Converter tray");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )
            .ok()?;
            let tb = wide("TaskbarCreated");
            let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(PCWSTR(tb.as_ptr())));
            let tray = Tray { hwnd: hwnd.0 as isize };
            if icon {
                tray.show_icon(tooltip);
            }
            Some(tray)
        }
    }

    fn h(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    pub fn show_icon(&self, tooltip: &str) {
        add_icon(self.h(), tooltip);
        if let Ok(mut g) = ICON_DATA.lock() {
            *g = Some((self.hwnd, tooltip.to_string()));
        }
    }

    pub fn set_tooltip(&self, tip: &str) {
        let mut d = base_data(self.h());
        d.uFlags = NIF_TIP | NIF_SHOWTIP;
        copy_into(&mut d.szTip, tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
        if let Ok(mut g) = ICON_DATA.lock() {
            if let Some(x) = g.as_mut() {
                x.1 = tip.to_string();
            }
        }
    }

    /// A Windows notification from the tray icon.
    pub fn notify(&self, title: &str, text: &str) {
        let mut d = base_data(self.h());
        d.uFlags = NIF_INFO;
        copy_into(&mut d.szInfoTitle, title);
        copy_into(&mut d.szInfo, text);
        d.dwInfoFlags = NIIF_INFO;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }

    pub fn set_menu(&self, items: Vec<MenuItem>) {
        if let Ok(mut m) = MENU.lock() {
            *m = items;
        }
    }

    pub fn remove_icon(&self) {
        let d = base_data(self.h());
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &d);
        }
        if let Ok(mut g) = ICON_DATA.lock() {
            *g = None;
        }
    }

    /// Register `spec` (e.g. "win+alt+v"). Returns false if it's invalid or another app owns it.
    pub fn set_hotkey(&self, spec: &str) -> bool {
        self.clear_hotkey();
        if spec.is_empty() {
            return true;
        }
        let Some((mods, vk)) = parse_hotkey(spec) else { return false };
        unsafe { RegisterHotKey(Some(self.h()), HOTKEY_ID, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk).is_ok() }
    }

    pub fn clear_hotkey(&self) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.h()), HOTKEY_ID);
        }
    }
}

pub const HOTKEY_CHOICES: &[(&str, &str)] = &[
    ("win+alt+v", "Win + Alt + V"),
    ("ctrl+alt+shift+v", "Ctrl + Alt + Shift + V"),
    ("win+shift+c", "Win + Shift + C"),
    ("ctrl+alt+c", "Ctrl + Alt + C"),
    ("", "Off"),
];

pub fn hotkey_label(spec: &str) -> String {
    if let Some((_, l)) = HOTKEY_CHOICES.iter().find(|(s, _)| *s == spec) {
        return l.to_string();
    }
    if spec.is_empty() {
        "Off".into()
    } else {
        spec.split('+').map(|p| {
            let mut c = p.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }).collect::<Vec<_>>().join(" + ")
    }
}

fn parse_hotkey(spec: &str) -> Option<(u32, u32)> {
    let parts: Vec<String> = spec.split('+').map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect();
    let (key, mods_s) = parts.split_last()?;
    let mut mods = 0;
    for m in mods_s {
        mods |= match m.as_str() {
            "alt" => 0x1,
            "ctrl" => 0x2,
            "shift" => 0x4,
            "win" => 0x8,
            _ => return None,
        };
    }
    let vk = if key.len() == 1 && key.chars().all(|c| c.is_ascii_alphanumeric()) {
        key.to_ascii_uppercase().chars().next()? as u32
    } else {
        let n = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())?;
        0x70 + n - 1
    };
    Some((mods, vk))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys() {
        assert_eq!(parse_hotkey("win+alt+v"), Some((0x9, 'V' as u32)));
        assert_eq!(parse_hotkey("ctrl+f5"), Some((0x2, 0x74)));
        assert_eq!(parse_hotkey("hyper+v"), None);
        assert_eq!(hotkey_label("win+alt+v"), "Win + Alt + V");
    }
}
