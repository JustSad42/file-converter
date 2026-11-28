//! Single-instance handling.
//!
//! Explorer starts one process per selected file. The first process becomes the "server" (and shows
//! the window); the others hand their file paths to it over a named pipe and exit straight away.

use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_INBOUND,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

use crate::winutil::{user_name, wide};

pub struct Listener(HANDLE);
unsafe impl Send for Listener {}

impl Listener {
    fn handle(&self) -> HANDLE {
        self.0
    }
}

fn address(channel: &str) -> Vec<u16> {
    // FILECONVERTER_INSTANCE: a separate instance for testing next to the installed app
    let inst = std::env::var("FILECONVERTER_INSTANCE").map(|s| format!("-{s}")).unwrap_or_default();
    wide(&format!(r"\\.\pipe\FileConverterRS{inst}-{}-{}", user_name(), channel))
}

/// Give files to a running instance. Returns false if none is running.
pub fn send(channel: &str, files: &[String]) -> bool {
    let name = address(channel);
    let payload = serde_json::to_vec(files).unwrap_or_default();
    for _ in 0..20 {
        let h = unsafe { CreateFileW(PCWSTR(name.as_ptr()), GENERIC_WRITE.0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None) };
        match h {
            Ok(h) => {
                let mut written = 0u32;
                let ok = unsafe { WriteFile(h, Some(&payload), Some(&mut written), None) }.is_ok();
                unsafe {
                    let _ = CloseHandle(h);
                }
                return ok;
            }
            Err(e) => {
                if e.code() == ERROR_PIPE_BUSY.to_hresult() {
                    unsafe {
                        let _ = WaitNamedPipeW(PCWSTR(name.as_ptr()), 2000);
                    }
                    continue;
                }
                return false;
            }
        }
    }
    false
}

fn create(channel: &str, first: bool) -> Option<HANDLE> {
    let name = address(channel);
    let mut mode = PIPE_ACCESS_INBOUND;
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            0,
            1 << 16,
            0,
            None,
        )
    };
    (!h.is_invalid()).then_some(h)
}

/// Become the server for `channel`, or pass files to the existing one.
/// Returns a Listener if this process should show the window, or None if the files were handed over.
pub fn claim(channel: &str, files: &[String]) -> Option<Listener> {
    for _ in 0..50 {
        if send(channel, files) {
            return None;
        }
        if let Some(h) = create(channel, true) {
            return Some(Listener(h));
        }
        std::thread::sleep(Duration::from_millis(100)); // another process won the race; send to it next loop
    }
    None
}

/// Receive file lists from later launches, on a background thread.
pub fn serve(listener: Listener, on_files: impl Fn(Vec<String>) + Send + 'static) {
    std::thread::spawn(move || {
        let h = listener.handle();
        loop {
            // A sender may connect (and even finish and leave) before we start listening: its data still waits
            // in the pipe, so ERROR_PIPE_CONNECTED and ERROR_NO_DATA both mean "read it".
            let connected = match unsafe { ConnectNamedPipe(h, None) } {
                Ok(()) => true,
                Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult() || e.code() == ERROR_NO_DATA.to_hresult(),
            };
            if connected {
                let mut data = vec![];
                let mut buf = [0u8; 8192];
                loop {
                    let mut n = 0u32;
                    if unsafe { ReadFile(h, Some(&mut buf), Some(&mut n), None) }.is_err() || n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n as usize]);
                }
                if let Ok(files) = serde_json::from_slice::<Vec<String>>(&data) {
                    on_files(files);
                }
            } else {
                std::thread::sleep(Duration::from_millis(50)); // a sender gave up mid-handshake; keep serving
            }
            unsafe {
                let _ = DisconnectNamedPipe(h);
            }
        }
    });
}
