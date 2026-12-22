//! "Remote session active" banner for the agent that runs as a service.
//!
//! That agent has no console window whose title could say so, and whoever is
//! at the machine must always be able to tell that somebody else is in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetSystemMetrics, MSG, PM_REMOVE, PeekMessageW, SM_CXSCREEN,
    TranslateMessage, WS_BORDER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

const WIDTH: i32 = 360;
const HEIGHT: i32 = 24;
/// `SS_CENTER | SS_CENTERIMAGE`: text centred both ways.
const CENTERED: u32 = 0x0001 | 0x0200;

/// On screen, at the top, until dropped.
pub struct Banner {
    gone: Arc<AtomicBool>,
}

impl Banner {
    pub fn show() -> Self {
        let gone = Arc::new(AtomicBool::new(false));
        let flag = gone.clone();
        // A window belongs to the thread that creates it, which must also
        // keep attending to its messages.
        std::thread::spawn(move || run(&flag));
        Self { gone }
    }
}

impl Drop for Banner {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::Relaxed);
    }
}

fn run(gone: &AtomicBool) {
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (class, text) = (wide("STATIC"), wide("VersaViewer — SESIÓN REMOTA ACTIVA"));
    // SAFETY: both strings are NUL-terminated and outlive the call; the
    // window is used and destroyed on this thread only.
    unsafe {
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            text.as_ptr(),
            WS_POPUP | WS_VISIBLE | WS_BORDER | CENTERED,
            (GetSystemMetrics(SM_CXSCREEN) - WIDTH) / 2,
            0,
            WIDTH,
            HEIGHT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if window.is_null() {
            eprintln!("could not show the session banner");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while !gone.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        DestroyWindow(window);
    }
}
