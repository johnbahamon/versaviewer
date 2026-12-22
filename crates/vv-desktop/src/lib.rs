//! Which Windows desktop is on screen, and working on it.
//!
//! Windows shows elevation prompts, the sign-in screen and Ctrl+Alt+Del on a
//! desktop of their own. Capture and input only reach the desktop their
//! *thread* is attached to, so those threads have to move along with the
//! screen. Only the system account may attach to the protected one; for an
//! agent running as the user it stays out of reach (ADR-0013).
//!
//! Everything here is a no-op outside Windows.

/// Whether this process can work on the desktop that is on screen now.
pub fn reachable() -> bool {
    #[cfg(windows)]
    {
        windows::reachable()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Attaches the calling thread to the desktop that is on screen, if it is
/// not on it already. For threads that capture or inject only: a thread that
/// owns windows cannot be moved. Without the rights to move, the thread
/// stays where it is.
pub fn follow() {
    #[cfg(windows)]
    windows::follow();
}

#[cfg(windows)]
mod windows {
    use std::cell::RefCell;
    use windows_sys::Win32::Foundation::{GENERIC_ALL, GetLastError};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop,
        SetThreadDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    /// A desktop handle this module opened.
    struct Desktop(HDESK);

    impl Desktop {
        fn on_screen(access: u32) -> Option<Self> {
            // SAFETY: no pointers go in; the handle is closed on drop.
            let handle = unsafe { OpenInputDesktop(0, 0, access) };
            (!handle.is_null()).then_some(Self(handle))
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            // SAFETY: opened by `on_screen` and closed only here.
            unsafe { CloseDesktop(self.0) };
        }
    }

    thread_local! {
        /// The desktop this thread was moved to: open for as long as it is there.
        static ATTACHED: RefCell<Option<Desktop>> = const { RefCell::new(None) };
    }

    /// Desktop name ("Default", "Winlogon"...); empty if it cannot be read.
    fn name(desktop: HDESK) -> String {
        let mut buffer = [0u16; 64];
        let mut needed = 0u32;
        // SAFETY: the buffer is writable for the size given, in bytes.
        let ok = unsafe {
            GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return String::new();
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..len])
    }

    pub fn reachable() -> bool {
        Desktop::on_screen(DESKTOP_READOBJECTS).is_some()
    }

    pub fn follow() {
        let Some(on_screen) = Desktop::on_screen(GENERIC_ALL) else { return };
        // SAFETY: no preconditions; the handle is borrowed, not ours to close.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        let target = name(on_screen.0);
        if name(current) == target {
            return;
        }
        // SAFETY: a valid handle, kept open below while the thread uses it.
        if unsafe { SetThreadDesktop(on_screen.0) } == 0 {
            // SAFETY: no preconditions.
            let code = unsafe { GetLastError() };
            tracing::warn!("cannot move this thread to the desktop {target:?} (error {code})");
            return;
        }
        tracing::info!("now working on the desktop {target:?}");
        // Replaces, and closes, the one the thread has just left.
        ATTACHED.with(|attached| *attached.borrow_mut() = Some(on_screen));
    }
}
