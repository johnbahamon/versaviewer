//! Clipboard sharing for one session (plain text, both directions).
//!
//! The two sides behave differently on purpose:
//!
//! * The **agent** watches its clipboard while the session lasts and shares
//!   what is copied during it. What was there before the session is never
//!   sent: the person at that machine did not copy it for the technician.
//! * The **viewer** shares its clipboard only when the UI asks
//!   ([`crate::viewer::ViewerHandle::share_clipboard`], e.g. when its window
//!   gets the focus), so text copied for some other application does not
//!   leave the machine just because a session is open.
//!
//! Either side can turn sharing off by configuring no [`ClipboardSource`].

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use vv_clipboard::{Clipboard, ClipboardSync, Local};

/// Opens the clipboard a session shares. Called once per session, on the
/// thread that then uses it.
pub type ClipboardSource = Arc<dyn Fn() -> anyhow::Result<Box<dyn Clipboard>> + Send + Sync>;

/// The operating system's clipboard.
pub fn system_clipboard() -> ClipboardSource {
    Arc::new(vv_clipboard::system)
}

/// How often the agent looks for a new copy. On Windows that is one counter
/// read; the clipboard itself is only opened after a change.
const WATCH_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Agent: share what is copied from now on.
    Watch,
    /// Viewer: share only on [`Worker::share_local`].
    OnDemand,
}

enum Command {
    /// Text received from the other side.
    Remote(String),
    ShareLocal,
}

/// The session's clipboard thread. Clipboard calls block, and some
/// platforms tie the clipboard object to the thread that opened it.
pub(crate) struct Worker {
    commands: std::sync::mpsc::Sender<Command>,
    thread: std::thread::JoinHandle<()>,
}

impl Worker {
    /// Starts sharing. Text for the other side arrives on `outgoing`.
    pub fn spawn(source: ClipboardSource, mode: Mode, outgoing: mpsc::UnboundedSender<String>) -> Self {
        let (commands, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("vv-clipboard".into())
            .spawn(move || run(source, mode, rx, outgoing))
            .expect("spawning clipboard thread");
        Self { commands, thread }
    }

    /// Puts text from the other side on the local clipboard.
    pub fn remote(&self, text: String) {
        let _ = self.commands.send(Command::Remote(text));
    }

    /// Shares the local clipboard now, if it holds something new.
    pub fn share_local(&self) {
        let _ = self.commands.send(Command::ShareLocal);
    }

    /// Stops sharing; join the returned thread off the async runtime.
    pub fn stop(self) -> std::thread::JoinHandle<()> {
        drop(self.commands);
        self.thread
    }
}

fn run(
    source: ClipboardSource,
    mode: Mode,
    commands: std::sync::mpsc::Receiver<Command>,
    outgoing: mpsc::UnboundedSender<String>,
) {
    use std::sync::mpsc::RecvTimeoutError;

    let mut sync = match source() {
        Ok(clipboard) => ClipboardSync::new(clipboard),
        Err(e) => {
            // The session is worth having without a shared clipboard.
            tracing::warn!("clipboard sharing unavailable: {e:#}");
            for _ in commands {}
            return;
        }
    };
    if mode == Mode::Watch {
        sync.skip_current();
    }

    loop {
        let command = match mode {
            Mode::Watch => match commands.recv_timeout(WATCH_INTERVAL) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => Command::ShareLocal,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            Mode::OnDemand => match commands.recv() {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        match command {
            Command::Remote(text) => match sync.apply_remote(&text) {
                Ok(()) => tracing::debug!(bytes = text.len(), "clipboard received"),
                Err(e) => tracing::warn!("received clipboard text not applied: {e:#}"),
            },
            Command::ShareLocal => match sync.poll_local() {
                Local::Unchanged => {}
                Local::Text(text) => {
                    tracing::debug!(bytes = text.len(), "clipboard shared");
                    if outgoing.send(text).is_err() {
                        break;
                    }
                }
                Local::TooLarge { encoded_bytes } => tracing::warn!(
                    "copied text not shared: {encoded_bytes} bytes exceeds the {} limit",
                    vv_clipboard::MAX_ENCODED_TEXT_BYTES
                ),
            },
        }
    }
}
