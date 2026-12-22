//! "Remote session active" banner for the agent that runs as a service.
//!
//! That agent has no console window whose title could say so, and whoever is
//! at the machine must always be able to tell that somebody else is in, and
//! to throw them out: ending the session takes no administrator rights.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetClientRect, GetSystemMetrics, MSG, PM_REMOVE, PeekMessageW,
    SM_CXSCREEN, TranslateMessage, WM_LBUTTONUP, WS_BORDER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

const LABEL_WIDTH: i32 = 280;
const BUTTON_WIDTH: i32 = 90;
const HEIGHT: i32 = 26;
/// `SS_CENTER | SS_CENTERIMAGE`: text centred both ways.
const CENTERED: u32 = 0x0001 | 0x0200;

/// On screen, at the top, until dropped.
pub struct Banner {
    gone: Arc<AtomicBool>,
}

impl Banner {
    /// `on_end`: called when the person at the machine presses the button.
    pub fn show(on_end: impl Fn() + Send + 'static) -> Self {
        let gone = Arc::new(AtomicBool::new(false));
        let flag = gone.clone();
        // A window belongs to the thread that creates it, which must also
        // keep attending to its messages.
        std::thread::spawn(move || run(&flag, on_end));
        Self { gone }
    }
}

impl Drop for Banner {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::Relaxed);
    }
}

fn run(gone: &AtomicBool, on_end: impl Fn()) {
    // SAFETY: no preconditions.
    let left = (unsafe { GetSystemMetrics(SM_CXSCREEN) } - LABEL_WIDTH - BUTTON_WIDTH) / 2;
    let label = window("STATIC", "VersaViewer: SESIÓN REMOTA ACTIVA", CENTERED | WS_BORDER, left, LABEL_WIDTH);
    let button = window("BUTTON", "Terminar", 0, left + LABEL_WIDTH, BUTTON_WIDTH);
    if label.is_null() || button.is_null() {
        eprintln!("could not show the whole session banner");
    }
    // SAFETY: both windows belong to this thread, which also destroys them;
    // `msg` and `area` are valid out-pointers (a null window just fails).
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while !gone.load(Ordering::Relaxed) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.hwnd == button && msg.message == WM_LBUTTONUP {
                    // As with any button, dragging off it before letting go
                    // is a change of mind.
                    let (x, y) = (msg.lParam as i16 as i32, (msg.lParam >> 16) as i16 as i32);
                    let mut area = RECT::default();
                    GetClientRect(button, &mut area);
                    if (0..area.right).contains(&x) && (0..area.bottom).contains(&y) {
                        on_end();
                    }
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        DestroyWindow(button);
        DestroyWindow(label);
    }
}

/// A window of its own at the top of the screen, above everything else and
/// never taking the keyboard from what the user is doing.
fn window(class: &str, text: &str, style: u32, left: i32, width: i32) -> HWND {
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (class, text) = (wide(class), wide(text));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            text.as_ptr(),
            WS_POPUP | WS_VISIBLE | style,
            left,
            0,
            width,
            HEIGHT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    }
}
