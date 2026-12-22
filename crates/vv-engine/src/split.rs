//! The desktop served by one process to another, over a pair of pipes.
//!
//! The *host* has the rights to work on the desktop and never touches the
//! network. The process that does ([`Remote`]) has no rights, and is the one
//! to assume an attacker may take over. So the host takes little from it:
//! open or close the desktop and the few commands of a session, all of them
//! bounded. How the desktop is shared is the host's own configuration, and
//! so is showing the local user that a session is on.
//!
//! On the wire: one byte for the kind, the length and the session number
//! (both `u32`, little endian), then the contents. Events that were still on
//! their way when a session ended are told by the number.

use crate::desktop::{Command, Event, Session, Source};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::mpsc;
use vv_codec::EncodedFrame;
use vv_protocol::control::ControlMessage;

/// Largest command the host reads: a clipboard text, with room to spare.
const MAX_COMMAND: usize = 256 * 1024;
/// Largest event: far beyond any encoded picture.
const MAX_EVENT: usize = 64 * 1024 * 1024;

type Out = Arc<Mutex<Box<dyn Write + Send>>>;

mod kind {
    pub const OPEN: u8 = 1;
    pub const CLOSE: u8 = 2;
    pub const CONNECTED: u8 = 3;
    pub const KEYFRAME: u8 = 4;
    pub const INPUT: u8 = 5;
    pub const SHARE_CLIPBOARD: u8 = 6;
    pub const CLIPBOARD: u8 = 7;

    pub const CONFIG: u8 = 32;
    pub const SHUTDOWN: u8 = 33;
    pub const SCREEN: u8 = 34;
    pub const NO_SCREEN: u8 = 35;
    pub const FRAME: u8 = 36;
    pub const VIDEO_STOPPED: u8 = 37;
    pub const BLOCKED: u8 = 38;
    pub const COPIED: u8 = 39;
    pub const END_REQUESTED: u8 = 40;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write(out: &Out, kind: u8, session: u32, parts: &[&[u8]]) -> Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut head = [0u8; 9];
    head[0] = kind;
    head[1..5].copy_from_slice(&u32::try_from(len)?.to_le_bytes());
    head[5..9].copy_from_slice(&session.to_le_bytes());
    let mut out = lock(out);
    out.write_all(&head)?;
    for part in parts {
        out.write_all(part)?;
    }
    out.flush()?;
    Ok(())
}

/// The next message, or `None` if the other side is gone.
fn read(input: &mut impl Read, max: usize) -> Result<Option<(u8, u32, Vec<u8>)>> {
    let mut head = [0u8; 9];
    if input.read_exact(&mut head).is_err() {
        return Ok(None);
    }
    let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let len = word(1) as usize;
    if len > max {
        bail!("a message of {len} bytes is over the limit of {max}");
    }
    let mut body = vec![0; len];
    if input.read_exact(&mut body).is_err() {
        return Ok(None);
    }
    Ok(Some((head[0], word(5), body)))
}

// ------------------------------------------------------------------ host

struct Open {
    session: u32,
    commands: Sender<Command>,
}

/// Lets the host's own user end the session that is on.
#[derive(Clone)]
pub struct HostEnder {
    session: u32,
    open: Arc<Mutex<Option<Open>>>,
    out: Out,
}

impl HostEnder {
    /// Stops sharing the desktop at once, whatever the other process does
    /// next, and asks it to say goodbye to the viewer.
    pub fn end(&self) {
        let mut open = lock(&self.open);
        if open.as_ref().is_some_and(|o| o.session == self.session) {
            *open = None;
            drop(open);
            let _ = write(&self.out, kind::END_REQUESTED, self.session, &[]);
        }
    }
}

/// The side that works on the desktop.
pub struct Host {
    out: Out,
}

impl Host {
    /// `args`: what the other process needs to know to do its work.
    pub fn new(output: impl Write + Send + 'static, args: &[String]) -> Result<Self> {
        let host = Self { out: Arc::new(Mutex::new(Box::new(output))) };
        write(&host.out, kind::CONFIG, 0, &[args.join("\n").as_bytes()])?;
        Ok(host)
    }

    /// Asks the other process to say goodbye to its viewer and exit.
    pub fn shutdown(&self) {
        let _ = write(&self.out, kind::SHUTDOWN, 0, &[]);
    }

    /// Serves the desktop until the other process is gone. `on_session` is
    /// called when a session starts (`Some`) and when it is over (`None`).
    pub fn serve(
        &self,
        mut input: impl Read,
        source: Source,
        on_session: impl Fn(Option<HostEnder>) + Send + Sync + 'static,
    ) -> Result<()> {
        let open: Arc<Mutex<Option<Open>>> = Arc::default();
        let on_session = Arc::new(on_session);
        let mut previous: Option<std::thread::JoinHandle<()>> = None;
        let result = loop {
            let (kind, session, body) = match read(&mut input, MAX_COMMAND) {
                Ok(Some(message)) => message,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            let command = match kind {
                kind::OPEN => {
                    // One session at a time, the last one completely over.
                    *lock(&open) = None;
                    if let Some(thread) = previous.take() {
                        let _ = thread.join();
                    }
                    match source() {
                        Ok(desktop) => {
                            *lock(&open) = Some(Open { session, commands: desktop.commands.clone() });
                            let ender = HostEnder { session, open: open.clone(), out: self.out.clone() };
                            on_session(Some(ender));
                            let (out, on_session) = (self.out.clone(), on_session.clone());
                            previous = Some(std::thread::spawn(move || {
                                forward(desktop, session, &out);
                                on_session(None);
                            }));
                        }
                        Err(e) => {
                            let _ = write(&self.out, kind::NO_SCREEN, session, &[format!("{e:#}").as_bytes()]);
                        }
                    }
                    continue;
                }
                kind::CLOSE => {
                    let mut open = lock(&open);
                    if open.as_ref().is_some_and(|o| o.session == session) {
                        *open = None;
                    }
                    continue;
                }
                kind::CONNECTED => Command::Connected,
                kind::KEYFRAME => Command::Keyframe,
                kind::SHARE_CLIPBOARD => Command::ShareClipboard,
                kind::INPUT => match std::str::from_utf8(&body).map(vv_protocol::decode::<ControlMessage>) {
                    Ok(Ok(msg)) => Command::Input(msg),
                    _ => break Err(anyhow::anyhow!("invalid input message")),
                },
                kind::CLIPBOARD => match String::from_utf8(body) {
                    Ok(text) => Command::Clipboard(text),
                    Err(_) => break Err(anyhow::anyhow!("invalid clipboard text")),
                },
                other => break Err(anyhow::anyhow!("unknown command {other}")),
            };
            if let Some(open) = &*lock(&open)
                && open.session == session
            {
                let _ = open.commands.send(command);
            }
        };
        *lock(&open) = None;
        if let Some(thread) = previous {
            let _ = thread.join();
        }
        result
    }
}

/// Passes the events of a session on until it is over.
fn forward(desktop: Session, session: u32, out: &Out) {
    let Session { commands, mut events, worker } = desktop;
    // The one in `Open` is what keeps the session going.
    drop(commands);
    while let Some(event) = events.blocking_recv() {
        // A broken pipe is noticed by whoever reads the commands; the events
        // are still taken, so that nobody waits on a full channel.
        let _ = match event {
            Event::Screen(Ok((width, height))) => {
                write(out, kind::SCREEN, session, &[&width.to_le_bytes(), &height.to_le_bytes()])
            }
            Event::Screen(Err(e)) => write(out, kind::NO_SCREEN, session, &[e.as_bytes()]),
            Event::Frame(frame, duration) => {
                let micros = duration.as_micros().min(u32::MAX as u128) as u32;
                write(
                    out,
                    kind::FRAME,
                    session,
                    &[&micros.to_le_bytes(), &[u8::from(frame.keyframe)], &frame.data],
                )
            }
            Event::VideoStopped => write(out, kind::VIDEO_STOPPED, session, &[]),
            Event::Blocked(blocked) => write(out, kind::BLOCKED, session, &[&[u8::from(blocked)]]),
            Event::Copied(text) => write(out, kind::COPIED, session, &[text.as_bytes()]),
            Event::EndRequested => write(out, kind::END_REQUESTED, session, &[]),
        };
    }
    let _ = worker.join();
}

// ---------------------------------------------------------------- remote

/// The side without rights over the desktop.
pub struct Remote {
    /// What the host said this process needs to know.
    pub args: Vec<String>,
    /// The host's desktop, for the agent's configuration.
    pub desktop: Source,
    /// Completes when the host wants this process to finish, or is gone.
    pub shutdown: tokio::sync::oneshot::Receiver<()>,
}

/// The session whose events are wanted now, and where they go.
type Current = Arc<Mutex<Option<(u32, mpsc::Sender<Event>)>>>;

/// Connects to the host. Blocks until it has sent its configuration.
pub fn connect(
    mut input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> Result<Remote> {
    let Some((kind::CONFIG, _, body)) = read(&mut input, MAX_EVENT)? else {
        bail!("the desktop host did not send its configuration");
    };
    let args = String::from_utf8(body)?.lines().map(str::to_owned).collect();
    let out: Out = Arc::new(Mutex::new(Box::new(output)));
    let current: Current = Arc::default();
    let (over, shutdown) = tokio::sync::oneshot::channel();

    let wanted = current.clone();
    std::thread::Builder::new().name("vv-desktop-events".into()).spawn(move || {
        let mut over = Some(over);
        if let Err(e) = receive(&mut input, &wanted, &mut over) {
            tracing::error!("desktop host: {e:#}");
        }
        // Whoever waits for more video learns that there is none.
        *lock(&wanted) = None;
        if let Some(over) = over {
            let _ = over.send(());
        }
    })?;

    let sessions = AtomicU32::new(1);
    let desktop: Source = Arc::new(move || {
        let session = sessions.fetch_add(1, Ordering::Relaxed);
        let (events_tx, events) = mpsc::channel(2);
        *lock(&current) = Some((session, events_tx));
        write(&out, kind::OPEN, session, &[]).context("the desktop host is gone")?;
        let (commands, requests) = std::sync::mpsc::channel::<Command>();
        let out = out.clone();
        let worker = std::thread::Builder::new().name("vv-desktop-commands".into()).spawn(move || {
            for command in requests {
                let sent = match command {
                    Command::Connected => write(&out, kind::CONNECTED, session, &[]),
                    Command::Keyframe => write(&out, kind::KEYFRAME, session, &[]),
                    Command::ShareClipboard => write(&out, kind::SHARE_CLIPBOARD, session, &[]),
                    Command::Input(msg) => match vv_protocol::encode(&msg) {
                        Ok(text) => write(&out, kind::INPUT, session, &[text.as_bytes()]),
                        Err(_) => continue,
                    },
                    // The host would take a longer one for an attack.
                    Command::Clipboard(text) if text.len() > MAX_COMMAND => continue,
                    Command::Clipboard(text) => write(&out, kind::CLIPBOARD, session, &[text.as_bytes()]),
                };
                if sent.is_err() {
                    return;
                }
            }
            let _ = write(&out, kind::CLOSE, session, &[]);
        })?;
        Ok(Session { commands, events, worker })
    });
    Ok(Remote { args, desktop, shutdown })
}

/// Hands events to the current session until the host is gone. `over` is told
/// when it asks to finish, but the session goes on meanwhile: cut short, it
/// could not say goodbye to the viewer, which would try to come back.
fn receive(
    input: &mut impl Read,
    current: &Current,
    over: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    let number = |b: &[u8]| Some(u32::from_le_bytes(b.try_into().ok()?));
    while let Some((kind, session, body)) = read(input, MAX_EVENT)? {
        let text = |body: Vec<u8>| String::from_utf8_lossy(&body).into_owned();
        let event = match kind {
            kind::SHUTDOWN => {
                if let Some(over) = over.take() {
                    let _ = over.send(());
                }
                continue;
            }
            kind::SCREEN => {
                let size = body.split_at_checked(4).and_then(|(w, h)| Some((number(w)?, number(h)?)));
                Event::Screen(Ok(size.context("malformed screen size")?))
            }
            kind::NO_SCREEN => Event::Screen(Err(text(body))),
            kind::FRAME => {
                let (head, data) = body.split_at_checked(5).context("malformed frame")?;
                let duration = Duration::from_micros(number(&head[..4]).unwrap_or(0).into());
                Event::Frame(EncodedFrame { data: data.to_vec(), keyframe: head[4] != 0 }, duration)
            }
            kind::VIDEO_STOPPED => Event::VideoStopped,
            kind::BLOCKED => Event::Blocked(body.first() == Some(&1)),
            kind::COPIED => Event::Copied(text(body)),
            kind::END_REQUESTED => Event::EndRequested,
            other => bail!("unknown event {other}"),
        };
        // Not while holding the lock: the session may be slow to take it.
        let wanted = lock(current).as_ref().filter(|(id, _)| *id == session).map(|(_, tx)| tx.clone());
        if let Some(tx) = wanted {
            let _ = tx.blocking_send(event); // fails once the session is over
        }
    }
    Ok(())
}
