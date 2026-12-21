//! Viewer (controlling side) session engine.
//!
//! The UI owns the window and the event loop; this module owns everything
//! else. The UI receives [`ViewerEvent`]s through a callback (called from
//! engine threads — the UI must hop to its own thread, e.g. via an event-loop
//! proxy) and sends input through [`ViewerHandle`].

use crate::clipboard::{self, ClipboardSource};
use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use vv_codec::{DecodedFrame, H264Decoder};
use vv_protocol::PROTOCOL_VERSION;
use vv_protocol::control::ControlMessage;
use vv_protocol::signal::{ClientMessage, ServerMessage};
use vv_transport::{ConnectionState, Peer, PeerEvent, Role, SignalingClient, TransportConfig};

/// How long the viewer waits for the remote user to accept.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(90);
const KEYFRAME_REQUEST_MIN_INTERVAL: Duration = Duration::from_millis(500);

pub struct ViewerConfig {
    pub signaling_url: String,
    pub device_id: String,
    pub password: String,
    pub transport: TransportConfig,
    /// Clipboard to share with the remote device; `None` shares none.
    pub clipboard: Option<ClipboardSource>,
}

#[derive(Debug)]
pub enum ViewerEvent {
    Status(String),
    Connected,
    ScreenInfo { width: u32, height: u32 },
    Frame(DecodedFrame),
    Ended(String),
}

/// What the UI asks of the session.
enum Command {
    /// Input/control message for the remote agent.
    Control(ControlMessage),
    ShareClipboard,
}

/// Handle for the UI to send input and end the session.
#[derive(Clone)]
pub struct ViewerHandle {
    commands: mpsc::UnboundedSender<Command>,
}

impl ViewerHandle {
    /// Queues an input/control message for the remote agent.
    pub fn send(&self, msg: ControlMessage) {
        let _ = self.commands.send(Command::Control(msg));
    }

    /// Sends the local clipboard text to the remote device if it changed
    /// since the last time. Call it when the user turns to the session
    /// (the window gets the focus): that is when a paste there can follow.
    /// Does nothing when the session shares no clipboard.
    pub fn share_clipboard(&self) {
        let _ = self.commands.send(Command::ShareClipboard);
    }

    pub fn disconnect(&self) {
        self.send(ControlMessage::Bye);
    }
}

type Sink = Arc<dyn Fn(ViewerEvent) + Send + Sync>;

/// Starts a viewer session on `runtime`. Events are delivered to `on_event`.
pub fn start_viewer(
    runtime: &tokio::runtime::Handle,
    config: ViewerConfig,
    on_event: impl Fn(ViewerEvent) + Send + Sync + 'static,
) -> ViewerHandle {
    let sink: Sink = Arc::new(on_event);
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    runtime.spawn(async move {
        let reason = match run(config, sink.clone(), commands_rx).await {
            Ok(reason) => reason,
            Err(e) => format!("{e:#}"),
        };
        sink(ViewerEvent::Ended(reason));
    });
    ViewerHandle { commands: commands_tx }
}

async fn run(
    config: ViewerConfig,
    sink: Sink,
    mut commands: mpsc::UnboundedReceiver<Command>,
) -> Result<String> {
    sink(ViewerEvent::Status(format!("Conectando a {}...", config.signaling_url)));
    let mut signaling = SignalingClient::connect(&config.signaling_url).await?;
    signaling.send(ClientMessage::Connect {
        device_id: config.device_id.clone(),
        password: config.password.clone(),
        protocol: PROTOCOL_VERSION,
    })?;
    sink(ViewerEvent::Status("Esperando autorización del equipo remoto...".into()));

    let session_id = tokio::time::timeout(CONSENT_TIMEOUT, async {
        loop {
            match signaling.recv().await {
                Some(ServerMessage::Accepted { session_id }) => return Ok(session_id),
                Some(ServerMessage::Rejected { reason, .. }) => bail!("conexión rechazada: {reason}"),
                Some(ServerMessage::Error { message }) => bail!("error del servidor: {message}"),
                Some(_) => continue,
                None => bail!("se perdió la conexión con el servidor de señalización"),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("el equipo remoto no respondió a tiempo"))??;

    sink(ViewerEvent::Status("Negociando conexión WebRTC...".into()));
    let (mut peer, events) = Peer::new(Role::Viewer, &config.transport).await?;
    let result = run_session(
        &mut peer,
        events,
        &mut signaling,
        &session_id,
        &sink,
        &mut commands,
        config.clipboard.as_ref(),
    )
    .await;

    let _ = signaling.send(ClientMessage::Hangup { session_id });
    peer.close().await;
    // Give the WebSocket writer a moment to flush the hangup.
    tokio::time::sleep(Duration::from_millis(100)).await;
    result
}

/// Negotiates and runs the session on `peer`. Returns the end reason.
async fn run_session(
    peer: &mut Peer,
    mut events: mpsc::UnboundedReceiver<PeerEvent>,
    signaling: &mut SignalingClient,
    session_id: &str,
    sink: &Sink,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    clipboard_source: Option<&ClipboardSource>,
) -> Result<String> {
    // Trickle ICE: the offer goes out right away and the candidates follow
    // (`PeerEvent::LocalCandidate`), so the loop below starts before the
    // answer is in and handles the whole negotiation.
    let offer = peer.create_offer().await?;
    signaling.send(ClientMessage::Sdp { session_id: session_id.to_owned(), sdp: offer })?;

    let decoder = spawn_decoder(sink.clone());
    let mut last_keyframe_request = Instant::now() - KEYFRAME_REQUEST_MIN_INTERVAL;
    let mut answered = false;
    let mut signaling_open = true;
    // Started when the control channel opens. A request to share that comes
    // before that (the window is focused while connecting) is kept for then.
    let mut shared_clipboard: Option<clipboard::Worker> = None;
    let mut share_when_open = false;
    let (copied_tx, mut copied_rx) = mpsc::unbounded_channel::<String>();

    let reason = loop {
        tokio::select! {
            evt = events.recv() => {
                let Some(evt) = evt else { break "conexión cerrada".to_string() };
                match evt {
                    PeerEvent::LocalCandidate(candidate) => {
                        let _ = signaling.send(ClientMessage::Candidate {
                            session_id: session_id.to_owned(),
                            candidate,
                        });
                    }
                    PeerEvent::State(ConnectionState::Connected) => {
                        sink(ViewerEvent::Connected);
                    }
                    PeerEvent::State(ConnectionState::Disconnected) => {
                        sink(ViewerEvent::Status("Conexión inestable, reintentando...".into()));
                    }
                    PeerEvent::State(s @ (ConnectionState::Failed | ConnectionState::Closed)) => {
                        break format!("conexión {s}");
                    }
                    PeerEvent::State(_) => {}
                    PeerEvent::ControlOpen => {
                        let _ = peer.send_control(&ControlMessage::RequestKeyframe).await;
                        if shared_clipboard.is_none()
                            && let Some(source) = clipboard_source
                        {
                            let worker = clipboard::Worker::spawn(
                                source.clone(),
                                clipboard::Mode::OnDemand,
                                copied_tx.clone(),
                            );
                            if std::mem::take(&mut share_when_open) {
                                worker.share_local();
                            }
                            shared_clipboard = Some(worker);
                        }
                    }
                    PeerEvent::ControlClosed => break "el canal de control se cerró".to_string(),
                    PeerEvent::Control(ControlMessage::ScreenInfo { width, height }) => {
                        sink(ViewerEvent::ScreenInfo { width, height });
                    }
                    PeerEvent::Control(ControlMessage::Bye) => break "sesión finalizada por el equipo remoto".to_string(),
                    PeerEvent::Control(ControlMessage::Clipboard { text }) => match &shared_clipboard {
                        Some(clipboard) => clipboard.remote(text),
                        None => tracing::debug!("clipboard text ignored: sharing is off"),
                    },
                    PeerEvent::Control(_) => {}
                    PeerEvent::VideoFrame(au) => {
                        if decoder.send(au).is_err() {
                            break "el decodificador se detuvo".to_string();
                        }
                    }
                    PeerEvent::VideoLoss => {
                        if last_keyframe_request.elapsed() >= KEYFRAME_REQUEST_MIN_INTERVAL {
                            last_keyframe_request = Instant::now();
                            let _ = peer.send_control(&ControlMessage::RequestKeyframe).await;
                        }
                    }
                }
            }
            command = commands.recv() => {
                match command {
                    None | Some(Command::Control(ControlMessage::Bye)) => {
                        let _ = peer.send_control(&ControlMessage::Bye).await;
                        break "sesión finalizada".to_string();
                    }
                    Some(Command::Control(msg)) => {
                        if let Err(e) = peer.send_control(&msg).await {
                            tracing::debug!("control send failed: {e}");
                        }
                    }
                    Some(Command::ShareClipboard) => match &shared_clipboard {
                        Some(clipboard) => clipboard.share_local(),
                        None => share_when_open = clipboard_source.is_some(),
                    },
                }
            }
            Some(text) = copied_rx.recv() => {
                if let Err(e) = peer.send_control(&ControlMessage::Clipboard { text }).await {
                    tracing::warn!("clipboard text not sent: {e:#}");
                }
            }
            msg = signaling.recv(), if signaling_open => {
                match msg {
                    Some(ServerMessage::Sdp { sdp, .. }) if !answered => {
                        peer.accept_answer(&sdp).await?;
                        answered = true;
                    }
                    Some(ServerMessage::Candidate { candidate, .. }) => {
                        if let Err(e) = peer.add_remote_candidate(&candidate).await {
                            tracing::warn!("remote ICE candidate ignored: {e:#}");
                        }
                    }
                    Some(ServerMessage::Hangup { .. }) => {
                        break "el equipo remoto cerró la sesión".to_string();
                    }
                    Some(_) => {}
                    None if !answered => {
                        bail!("se perdió la conexión con el servidor de señalización");
                    }
                    None => {
                        // Signaling is only needed to set the session up; once
                        // negotiated, media and input are peer-to-peer.
                        signaling_open = false;
                        tracing::warn!("signaling connection lost; the session continues peer-to-peer");
                    }
                }
            }
        }
    };
    if let Some(clipboard) = shared_clipboard {
        // Not joined: it ends by itself, at most one clipboard call later.
        drop(clipboard.stop());
    }
    Ok(reason)
}

/// Decoding happens on its own thread: it's CPU-bound and must not stall the
/// network event loop.
fn spawn_decoder(sink: Sink) -> std::sync::mpsc::Sender<Bytes> {
    let (tx, rx) = std::sync::mpsc::channel::<Bytes>();
    std::thread::Builder::new()
        .name("vv-decoder".into())
        .spawn(move || {
            let mut decoder = match H264Decoder::new() {
                Ok(d) => d,
                Err(e) => {
                    sink(ViewerEvent::Ended(format!("no se pudo crear el decodificador: {e:#}")));
                    return;
                }
            };
            let mut errors = 0u32;
            let (mut since, mut frames, mut bytes, mut busy) =
                (Instant::now(), 0u32, 0usize, Duration::ZERO);
            for au in rx {
                let t = Instant::now();
                let result = decoder.decode(&au);
                busy += t.elapsed();
                bytes += au.len();
                match result {
                    Ok(Some(frame)) => {
                        frames += 1;
                        sink(ViewerEvent::Frame(frame));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        errors += 1;
                        if errors == 1 || errors.is_multiple_of(100) {
                            tracing::warn!("H.264 decode error #{errors}: {e:#}");
                        }
                    }
                }
                let secs = since.elapsed().as_secs_f32();
                if secs >= 5.0 {
                    tracing::info!(
                        fps = format!("{:.1}", frames as f32 / secs),
                        kbps = format!("{:.0}", bytes as f32 * 8.0 / 1000.0 / secs),
                        decode_ms = format!("{:.1}", busy.as_secs_f32() * 1000.0 / frames.max(1) as f32),
                        decode_errors = errors,
                        "receive stats"
                    );
                    (since, frames, bytes, busy) = (Instant::now(), 0, 0, Duration::ZERO);
                }
            }
        })
        .expect("spawning decoder thread");
    tx
}
