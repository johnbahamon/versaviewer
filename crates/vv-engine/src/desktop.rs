//! The desktop as a session sees it: encoded video, input, clipboard.
//!
//! Everything that needs access to the machine is behind [`Session`], a pair
//! of channels. What serves them can be threads of this process ([`local`])
//! or another process ([`crate::split`]), so that the one that talks to the
//! network needs no rights over the machine.

use crate::agent::{VideoOptions, spawn_input, spawn_video};
use crate::clipboard::{self, ClipboardSource};
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use vv_codec::{EncodedFrame, EncoderSettings};
use vv_protocol::control::ControlMessage;

/// How often to look at whether the screen is still ours to work on (see
/// [`ControlMessage::ScreenBlocked`]).
pub(crate) const SCREEN_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// How long a copied text may wait for the desktop thread to notice it.
const POLL: Duration = Duration::from_millis(100);

/// What a session asks of the desktop. Dropping the sender ends it.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// The viewer can receive video from now on.
    Connected,
    Keyframe,
    Input(ControlMessage),
    /// Text can reach the viewer from now on: start sharing the clipboard.
    ShareClipboard,
    /// Text the viewer shared.
    Clipboard(String),
}

pub enum Event {
    /// Video is ready, with this size; or cannot be had.
    Screen(Result<(u32, u32), String>),
    Frame(EncodedFrame, Duration),
    VideoStopped,
    /// See [`ControlMessage::ScreenBlocked`].
    Blocked(bool),
    Copied(String),
    /// The person at the machine wants the session over.
    EndRequested,
}

/// The desktop during one session.
pub struct Session {
    pub commands: Sender<Command>,
    pub events: mpsc::Receiver<Event>,
    /// Finishes once `commands` is dropped and the desktop is released.
    pub worker: std::thread::JoinHandle<()>,
}

/// Opens the desktop for one session.
pub type Source = Arc<dyn Fn() -> Result<Session> + Send + Sync>;

/// How to share this machine's desktop.
#[derive(Clone)]
pub struct Options {
    /// Display index; the primary one if `None`.
    pub display: Option<usize>,
    pub encoder: EncoderSettings,
    pub video: VideoOptions,
    /// Clipboard to share with the viewer; `None` shares none.
    pub clipboard: Option<ClipboardSource>,
}

/// This machine's desktop, worked on by this process.
pub fn local(options: Options) -> Source {
    Arc::new(move || open(&options))
}

fn open(options: &Options) -> Result<Session> {
    let (input, input_thread) = spawn_input(options.display)?;
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(true));
    // Video is only encoded once the viewer can receive it.
    let connected = Arc::new(AtomicBool::new(false));
    let (events_tx, events) = mpsc::channel(2);
    let video = spawn_video(
        options.display,
        options.encoder,
        options.video,
        events_tx.clone(),
        keyframe.clone(),
        connected.clone(),
        stop.clone(),
    );
    let source = options.clipboard.clone();
    let (commands, requests) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new().name("vv-desktop".into()).spawn(move || {
        let mut shared: Option<clipboard::Worker> = None;
        let (copied_tx, mut copied) = mpsc::unbounded_channel::<String>();
        let mut blocked = false;
        let mut checked: Option<Instant> = None;
        loop {
            match requests.recv_timeout(POLL) {
                Ok(Command::Connected) => {
                    keyframe.store(true, Ordering::Relaxed);
                    connected.store(true, Ordering::Relaxed);
                }
                Ok(Command::Keyframe) => keyframe.store(true, Ordering::Relaxed),
                Ok(Command::Input(msg)) => {
                    let _ = input.send(msg);
                }
                Ok(Command::ShareClipboard) => {
                    if shared.is_none()
                        && let Some(source) = &source
                    {
                        shared = Some(clipboard::Worker::spawn(
                            source.clone(),
                            clipboard::Mode::Watch,
                            copied_tx.clone(),
                        ));
                    }
                }
                Ok(Command::Clipboard(text)) => match &shared {
                    Some(clipboard) => clipboard.remote(text),
                    None => tracing::debug!("clipboard text ignored: sharing is off"),
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(text) = copied.try_recv() {
                let _ = events_tx.blocking_send(Event::Copied(text));
            }
            // The system may put a screen of its own in front (an elevation
            // prompt, the sign-in screen) that is out of this process's
            // reach. The session goes on, and the viewer is told why its
            // picture stands still.
            if checked.is_none_or(|t| t.elapsed() >= SCREEN_CHECK_INTERVAL) {
                checked = Some(Instant::now());
                let now = !vv_desktop::reachable();
                if now != blocked {
                    blocked = now;
                    if blocked {
                        tracing::info!(
                            "the system is showing a protected screen: nothing to capture or control until it is dismissed"
                        );
                    } else {
                        tracing::info!("the screen is back");
                        // The picture the viewer kept is from before.
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    let _ = events_tx.blocking_send(Event::Blocked(blocked));
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        drop(input); // the input thread releases held keys and exits
        let clipboard_thread = shared.map(clipboard::Worker::stop);
        let _ = video.join();
        let _ = input_thread.join();
        if let Some(thread) = clipboard_thread {
            let _ = thread.join();
        }
    })?;
    Ok(Session { commands, events, worker })
}
