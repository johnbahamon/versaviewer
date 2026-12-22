//! The consent question as the local user sees it: a dialog on Windows, a
//! line in the console elsewhere.
//!
//! Either way it leaves the screen when nobody waits for the answer any more
//! (the viewer gave up, the server went away). A question left behind would
//! be answered into the void, and the yes somebody gives it has to be about
//! the request they are looking at.

use std::time::Duration;
use vv_engine::agent::{ConsentPrompt, ConsentRequest};

/// How often a question on screen checks that somebody still waits for it.
const WITHDRAWAL_POLL: Duration = Duration::from_millis(100);

pub struct LocalConsent;

impl LocalConsent {
    /// Call once at startup if sessions will need consent. Where the answer
    /// is typed in the console, this starts listening to it right away: only
    /// then can a line typed before a question be told from its answer.
    pub fn prepare() {
        #[cfg(not(windows))]
        console::lines();
    }
}

impl ConsentPrompt for LocalConsent {
    fn ask(&self, request: &ConsentRequest) -> bool {
        // Gone before it could be shown: not worth a flash on the screen.
        !request.is_withdrawn() && ask(request)
    }
}

/// What the session would also share, for the consent prompt.
fn clipboard_notice(request: &ConsentRequest) -> &'static str {
    if request.shares_clipboard {
        "También recibirá el texto que usted copie durante la sesión (portapapeles)."
    } else {
        ""
    }
}

#[cfg(windows)]
fn ask(request: &ConsentRequest) -> bool {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST, MB_YESNO,
        MessageBoxW,
    };
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let notice = clipboard_notice(request);
    let text = wide(&format!(
        "Un técnico solicita acceso remoto a este equipo.\n\n\
         Podrá VER su pantalla y CONTROLAR el mouse y el teclado.\n\
         {notice}{}\n\
         ¿Desea permitir la conexión?",
        if notice.is_empty() { "" } else { "\n" }
    ));
    let title = wide("VersaViewer — Solicitud de acceso remoto");

    // The dialog will belong to this thread, which is how the watcher finds
    // it: the call that shows it only returns once it is closed.
    // SAFETY: no preconditions.
    let thread = unsafe { GetCurrentThreadId() };
    let closed = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (request, closed) = (request.clone(), closed.clone());
        std::thread::spawn(move || {
            while !closed.load(Ordering::Relaxed) {
                if request.is_withdrawn() {
                    // Every round until it is gone: it may not be up yet.
                    dismiss_dialogs(thread);
                }
                std::thread::sleep(WITHDRAWAL_POLL);
            }
        })
    };
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the call.
    let result = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND | MB_SYSTEMMODAL,
        )
    };
    closed.store(true, Ordering::Relaxed);
    let _ = watcher.join();

    if request.is_withdrawn() {
        println!("  La solicitud de acceso se retiró antes de que la respondiera.\n");
        return false;
    }
    result == IDYES
}

/// Closes the dialogs of `thread` as their "No" button would: a message box
/// that offers only Yes and No has no Close to send.
#[cfg(windows)]
fn dismiss_dialogs(thread: u32) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetClassNameW, IDNO, PostMessageW, WM_COMMAND,
    };
    use windows_sys::core::BOOL;

    unsafe extern "system" fn dismiss(window: HWND, _: LPARAM) -> BOOL {
        // The window class of every system dialog, message boxes included.
        // A thread also owns windows that are not ours to close (input
        // method helpers, for one).
        const DIALOG: [u16; 6] = [0x23, 0x33, 0x32, 0x37, 0x37, 0x30]; // "#32770"
        let mut class = [0u16; 16];
        // SAFETY: `class` is writable for the length given.
        let len = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) };
        if len > 0 && class[..len as usize] == DIALOG {
            // SAFETY: no memory is shared; a handle that has just died is refused.
            unsafe { PostMessageW(window, WM_COMMAND, IDNO as usize, 0) };
        }
        1 // on to the next window
    }
    // SAFETY: the callback is a plain function and is given no context.
    unsafe { EnumThreadWindows(thread, Some(dismiss), 0) };
}

/// Lines typed in the console, for answers. One reader for the life of the
/// process: a read that is already waiting on standard input cannot be taken
/// back, so a question that came and went would swallow the answer to the
/// next one.
#[cfg(not(windows))]
mod console {
    use std::io::BufRead;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Mutex, OnceLock};

    pub fn lines() -> &'static Mutex<Receiver<String>> {
        static LINES: OnceLock<Mutex<Receiver<String>>> = OnceLock::new();
        LINES.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines() {
                    let Ok(line) = line else { break };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            Mutex::new(rx)
        })
    }
}

#[cfg(not(windows))]
fn ask(request: &ConsentRequest) -> bool {
    use std::io::Write;
    use std::sync::mpsc::RecvTimeoutError;

    // Held for as long as the question is up: one question at a time.
    let lines = console::lines().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Whatever was typed before this question is not an answer to it.
    while lines.try_recv().is_ok() {}

    println!("\n>>> Un técnico solicita acceso remoto (ver pantalla y controlar mouse/teclado).");
    let notice = clipboard_notice(request);
    if !notice.is_empty() {
        println!(">>> {notice}");
    }
    print!(">>> ¿Permitir? [s/N]: ");
    let _ = std::io::stdout().flush();
    loop {
        match lines.recv_timeout(WITHDRAWAL_POLL) {
            Ok(line) => {
                return matches!(line.trim().to_lowercase().as_str(), "s" | "si" | "sí" | "y" | "yes");
            }
            Err(RecvTimeoutError::Timeout) if !request.is_withdrawn() => {}
            Err(RecvTimeoutError::Timeout) => {
                println!("\n>>> La solicitud de acceso se retiró antes de que la respondiera.");
                return false;
            }
            // Standard input is closed: there is nobody to ask.
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}
