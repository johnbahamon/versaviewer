//! Viewer (controlling side) session engine.
//!
//! The UI owns the window and the event loop; this module owns everything
//! else. The UI receives [`ViewerEvent`]s through a callback (called from
//! engine threads — the UI must hop to its own thread, e.g. via an event-loop
//! proxy) and sends input through [`ViewerHandle`].
//!
//! A session that drops (network change, the agent restarting, a connection
//! that stops responding) is started again automatically when the agent
//! allows it and [`ViewerConfig::reconnect_window`] is set: the UI gets
//! [`ViewerEvent::Reconnecting`] and then the usual events of a new session.
//! Sessions ended on purpose by either side are never restarted.

use crate::auth::{Party, SessionKey, ViewerAuth};
use crate::backoff::Backoff;
use crate::clipboard::{self, ClipboardSource};
use anyhow::Result;
use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use vv_codec::{DecodedFrame, H264Decoder};
use vv_protocol::PROTOCOL_VERSION;
use vv_protocol::control::ControlMessage;
use vv_protocol::signal::{ClientMessage, ServerMessage, rejection};
use vv_transport::{ConnectionState, Peer, PeerEvent, Role, SignalingClient, TransportConfig};

/// How long the viewer waits for the remote user to accept.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(90);
/// The same wait when reconnecting. Nobody has to accept then (only
/// unattended sessions are resumed), so an agent that takes this long is not
/// answering: typically the server has not yet noticed that it is gone.
const RECONNECT_ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
const KEYFRAME_REQUEST_MIN_INTERVAL: Duration = Duration::from_millis(500);
/// How long a dropped session is tried again by default before giving up.
pub const DEFAULT_RECONNECT_WINDOW: Duration = Duration::from_secs(120);
/// Delays between reconnection attempts. The cap keeps a waiting viewer well
/// under the signaling server's limit of connection attempts per minute.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// A session that lasted this long counts as recovered. One that keeps
/// dropping sooner is the same outage still going on: it gets no fresh
/// reconnection window, so the retries end.
const STABLE_SESSION: Duration = Duration::from_secs(10);

pub struct ViewerConfig {
    pub signaling_url: String,
    pub device_id: String,
    pub password: String,
    pub transport: TransportConfig,
    /// Clipboard to share with the remote device; `None` shares none.
    pub clipboard: Option<ClipboardSource>,
    /// For how long a dropped session is tried again; `None` never retries.
    /// Only takes effect when the agent allows reconnecting (unattended
    /// access): a session that needs the remote user's consent ends for good.
    pub reconnect_window: Option<Duration>,
}

#[derive(Debug)]
pub enum ViewerEvent {
    Status(String),
    Connected,
    /// The session dropped and is being started again; the next attempt is
    /// in `retry_in`. Followed by `Connected` or, if it cannot be recovered,
    /// `Ended`.
    Reconnecting { reason: String, retry_in: Duration },
    ScreenInfo { width: u32, height: u32 },
    /// The remote system is showing (`true`) or has stopped showing a screen
    /// that the agent can neither capture nor control: the picture stands
    /// still and input goes nowhere meanwhile. A new connection starts
    /// unblocked.
    ScreenBlocked(bool),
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
        let reason = run(config, sink.clone(), commands_rx).await;
        sink(ViewerEvent::Ended(reason));
    });
    ViewerHandle { commands: commands_tx }
}

/// How a connection attempt, or the session it led to, ended.
enum Ended {
    /// On purpose, or in a way that trying again cannot fix.
    Final(String),
    /// Dropped, or the agent cannot be reached right now.
    Lost(String),
}

/// What one attempt achieved; decides whether another one follows.
#[derive(Default)]
struct Progress {
    /// When the peer connection came up, if it did.
    connected_at: Option<Instant>,
    /// The agent said a dropped session may be started again as is.
    resumable: bool,
}

/// Why a lost session is not tried again.
#[derive(Debug, PartialEq, Eq)]
enum GaveUp {
    /// There is nothing to resume, or resuming is not allowed.
    NotResumable,
    /// The session could not be brought back within the window.
    OutOfTime,
}

/// Decides whether a lost session is started again, and when.
struct Recovery {
    window: Option<Duration>,
    retry: Backoff,
    /// Set while a dropped session is being recovered: it has to be back by then.
    until: Option<Instant>,
}

impl Recovery {
    fn new(window: Option<Duration>) -> Self {
        Self { window, retry: Backoff::new(RETRY_MIN, RETRY_MAX), until: None }
    }

    /// Called at `now`, when an attempt has ended as lost: how long to wait
    /// before the next one.
    fn next_attempt(&mut self, progress: &Progress, now: Instant) -> Result<Duration, GaveUp> {
        let window = self.window.ok_or(GaveUp::NotResumable)?;
        if let Some(connected_at) = progress.connected_at {
            if !progress.resumable {
                return Err(GaveUp::NotResumable);
            }
            let stable = now.duration_since(connected_at) >= STABLE_SESSION;
            if stable {
                self.retry.reset();
            }
            if stable || self.until.is_none() {
                self.until = Some(now + window);
            }
        }
        // No session to recover: the very first attempt failed.
        let deadline = self.until.ok_or(GaveUp::NotResumable)?;
        let delay = self.retry.next_delay();
        if now + delay > deadline {
            return Err(GaveUp::OutOfTime);
        }
        Ok(delay)
    }
}

/// Runs the session, starting it again after a drop while that is allowed.
/// Returns why it finally ended.
async fn run(
    config: ViewerConfig,
    sink: Sink,
    mut commands: mpsc::UnboundedReceiver<Command>,
) -> String {
    let mut recovery = Recovery::new(config.reconnect_window);
    loop {
        let mut progress = Progress::default();
        let reconnecting = recovery.until.is_some();
        let attempt = connect_once(&config, &sink, &mut commands, &mut progress, reconnecting);
        let ended = match attempt.await {
            Ok(ended) => ended,
            Err(e) => Ended::Final(format!("{e:#}")),
        };
        let reason = match ended {
            Ended::Final(reason) => return reason,
            Ended::Lost(reason) => reason,
        };
        let retry_in = match recovery.next_attempt(&progress, Instant::now()) {
            Ok(retry_in) => retry_in,
            Err(GaveUp::NotResumable) => return reason,
            Err(GaveUp::OutOfTime) => return format!("{reason} (no se pudo reconectar)"),
        };
        tracing::info!("session lost ({reason}); reconnecting in {retry_in:.1?}");
        sink(ViewerEvent::Reconnecting { reason, retry_in });
        if !wait_to_retry(retry_in, &mut commands).await {
            return "sesión finalizada".into();
        }
    }
}

/// Waits before the next attempt. `false` if the user ended the session
/// meanwhile.
async fn wait_to_retry(delay: Duration, commands: &mut mpsc::UnboundedReceiver<Command>) -> bool {
    let wake = tokio::time::sleep(delay);
    tokio::pin!(wake);
    loop {
        tokio::select! {
            _ = &mut wake => return true,
            command = commands.recv() => match command {
                None | Some(Command::Control(ControlMessage::Bye)) => return false,
                Some(_) => {} // input for a session that is not there: dropped
            }
        }
    }
}

/// A rejection that can clear up by itself is worth another try: the agent
/// is not registered (restarting, or it lost the server too) or has not yet
/// noticed that the previous session dropped.
fn rejected(reason: String) -> Ended {
    let text = format!("conexión rechazada: {reason}");
    match reason.as_str() {
        rejection::DEVICE_OFFLINE | rejection::BUSY => Ended::Lost(text),
        _ => Ended::Final(text),
    }
}

/// One attempt: asks for the session and, if granted, runs it to its end.
async fn connect_once(
    config: &ViewerConfig,
    sink: &Sink,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    progress: &mut Progress,
    reconnecting: bool,
) -> Result<Ended> {
    sink(ViewerEvent::Status(format!("Conectando a {}...", config.signaling_url)));
    let mut signaling = match SignalingClient::connect(&config.signaling_url).await {
        Ok(signaling) => signaling,
        Err(e) if e.is_retryable() => return Ok(Ended::Lost(e.to_string())),
        Err(e) => return Err(e.into()),
    };
    // The password stays here. What goes out opens a key exchange that only
    // someone with the same password can complete (see `crate::auth`).
    let (auth, hello) = ViewerAuth::start(&config.password, &config.device_id);
    let mut auth = Some(auth);
    signaling.send(ClientMessage::Connect {
        device_id: config.device_id.clone(),
        hello,
        protocol: PROTOCOL_VERSION,
    })?;
    sink(ViewerEvent::Status("Esperando autorización del equipo remoto...".into()));

    let mut key: Option<SessionKey> = None;
    let answer_timeout = if reconnecting { RECONNECT_ANSWER_TIMEOUT } else { CONSENT_TIMEOUT };
    let answer = tokio::time::timeout(answer_timeout, async {
        loop {
            match signaling.recv().await {
                Some(ServerMessage::Challenge { session_id, challenge }) => {
                    let Some(auth) = auth.take() else { continue }; // answered already
                    let session_key = auth
                        .finish(&challenge)
                        .map_err(|e| Ended::Final(format!("respuesta inválida del equipo remoto: {e:#}")))?;
                    let proof = session_key.proof(Party::Viewer, &session_id);
                    key = Some(session_key);
                    if signaling.send(ClientMessage::Proof { session_id, proof }).is_err() {
                        return Err(Ended::Lost(
                            "se perdió la conexión con el servidor de señalización".into(),
                        ));
                    }
                }
                Some(ServerMessage::Accepted { session_id, proof }) => {
                    // Only the real agent can prove it holds the same key. A
                    // server, or someone in between, accepting on its behalf
                    // cannot.
                    let proved = key
                        .as_ref()
                        .is_some_and(|key| key.verify_proof(Party::Agent, &session_id, &proof));
                    if !proved {
                        return Err(Ended::Final(
                            "el equipo remoto no demostró conocer la contraseña: conexión no fiable".into(),
                        ));
                    }
                    return Ok(session_id);
                }
                Some(ServerMessage::Rejected { reason, .. }) => return Err(rejected(reason)),
                Some(ServerMessage::Error { message }) => {
                    return Err(Ended::Final(format!("error del servidor: {message}")));
                }
                // The request died with the agent's connection to the server.
                Some(ServerMessage::Hangup { .. }) => {
                    return Err(Ended::Lost("el equipo remoto dejó de estar disponible".into()));
                }
                Some(_) => continue,
                None => {
                    return Err(Ended::Lost(
                        "se perdió la conexión con el servidor de señalización".into(),
                    ));
                }
            }
        }
    })
    .await;
    let (session_id, key) = match (answer, key) {
        (Ok(Ok(session_id)), Some(key)) => (session_id, key),
        (Ok(Ok(_)), None) => unreachable!("accepted only after the key exchange"),
        (Ok(Err(ended)), _) => return Ok(ended),
        (Err(_), _) => {
            let reason = "el equipo remoto no respondió a tiempo".to_owned();
            return Ok(if reconnecting { Ended::Lost(reason) } else { Ended::Final(reason) });
        }
    };

    sink(ViewerEvent::Status("Negociando conexión WebRTC...".into()));
    let (mut peer, events) = Peer::new(Role::Viewer, &config.transport).await?;
    let result = run_session(
        &mut peer,
        events,
        &mut signaling,
        &session_id,
        &key,
        sink,
        commands,
        config.clipboard.as_ref(),
        progress,
    )
    .await;

    // Also what frees the agent for the next attempt when it has not noticed
    // the drop by itself yet.
    let _ = signaling.send(ClientMessage::Hangup { session_id });
    peer.close().await;
    // Give the WebSocket writer a moment to flush the hangup.
    tokio::time::sleep(Duration::from_millis(100)).await;
    result
}

/// Negotiates and runs the session on `peer`. Returns how it ended.
#[allow(clippy::too_many_arguments)]
async fn run_session(
    peer: &mut Peer,
    mut events: mpsc::UnboundedReceiver<PeerEvent>,
    signaling: &mut SignalingClient,
    session_id: &str,
    key: &SessionKey,
    sink: &Sink,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    clipboard_source: Option<&ClipboardSource>,
    progress: &mut Progress,
) -> Result<Ended> {
    // Trickle ICE: the offer goes out right away and the candidates follow
    // (`PeerEvent::LocalCandidate`), so the loop below starts before the
    // answer is in and handles the whole negotiation.
    let offer = peer.create_offer().await?;
    // Signed with the session key: the offer names this viewer's DTLS
    // certificate, and the agent only trusts it coming from whoever proved
    // the password.
    signaling.send(ClientMessage::Sdp {
        mac: key.sign_sdp(Party::Viewer, session_id, &offer),
        session_id: session_id.to_owned(),
        sdp: offer,
    })?;

    let decoder = spawn_decoder(sink.clone());
    let mut last_keyframe_request = Instant::now() - KEYFRAME_REQUEST_MIN_INTERVAL;
    let mut answered = false;
    let mut signaling_open = true;
    // Started when the control channel opens. A request to share that comes
    // before that (the window is focused while connecting) is kept for then.
    let mut shared_clipboard: Option<clipboard::Worker> = None;
    let mut share_when_open = false;
    let (copied_tx, mut copied_rx) = mpsc::unbounded_channel::<String>();
    let lost = |reason: &str| Ended::Lost(reason.to_owned());

    let ended = loop {
        tokio::select! {
            evt = events.recv() => {
                let Some(evt) = evt else { break lost("conexión cerrada") };
                match evt {
                    PeerEvent::LocalCandidate(candidate) => {
                        let _ = signaling.send(ClientMessage::Candidate {
                            session_id: session_id.to_owned(),
                            candidate,
                        });
                    }
                    PeerEvent::State(ConnectionState::Connected) => {
                        progress.connected_at.get_or_insert_with(Instant::now);
                        sink(ViewerEvent::Connected);
                    }
                    PeerEvent::State(ConnectionState::Disconnected) => {
                        sink(ViewerEvent::Status("Conexión inestable, reintentando...".into()));
                    }
                    // Failed: no reply from the other side for about half a
                    // minute (the ICE timeouts).
                    PeerEvent::State(ConnectionState::Failed) => {
                        break lost("se perdió la conexión con el equipo remoto");
                    }
                    PeerEvent::State(ConnectionState::Closed) => break lost("conexión cerrada"),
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
                    // The agent closes the channel when its side of the
                    // session ends for any reason other than a goodbye.
                    PeerEvent::ControlClosed => break lost("el canal de control se cerró"),
                    PeerEvent::Control(ControlMessage::ScreenInfo { width, height }) => {
                        sink(ViewerEvent::ScreenInfo { width, height });
                    }
                    PeerEvent::Control(ControlMessage::SessionInfo { reconnect }) => {
                        progress.resumable = reconnect;
                    }
                    PeerEvent::Control(ControlMessage::ScreenBlocked { blocked }) => {
                        sink(ViewerEvent::ScreenBlocked(blocked));
                    }
                    PeerEvent::Control(ControlMessage::Bye) => {
                        break Ended::Final("sesión finalizada por el equipo remoto".into());
                    }
                    PeerEvent::Control(ControlMessage::Clipboard { text }) => match &shared_clipboard {
                        Some(clipboard) => clipboard.remote(text),
                        None => tracing::debug!("clipboard text ignored: sharing is off"),
                    },
                    PeerEvent::Control(_) => {}
                    PeerEvent::VideoFrame(au) => {
                        if decoder.send(au).is_err() {
                            break Ended::Final("el decodificador se detuvo".into());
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
                        break Ended::Final("sesión finalizada".into());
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
                    Some(ServerMessage::Sdp { sdp, mac, .. }) if !answered => {
                        // The answer names the agent's DTLS certificate. If it
                        // is not the one the agent signed, the channel would
                        // end at someone else.
                        if !key.verify_sdp(Party::Agent, session_id, &sdp, &mac) {
                            break Ended::Final(
                                "la respuesta del equipo remoto no está firmada con la clave de sesión: \
                                 conexión no fiable"
                                    .into(),
                            );
                        }
                        peer.accept_answer(&sdp).await?;
                        answered = true;
                    }
                    Some(ServerMessage::Candidate { candidate, .. }) => {
                        if let Err(e) = peer.add_remote_candidate(&candidate).await {
                            tracing::warn!("remote ICE candidate ignored: {e:#}");
                        }
                    }
                    // The agent's session ended, or the server lost the agent.
                    Some(ServerMessage::Hangup { .. }) => {
                        break lost("el equipo remoto cerró la sesión");
                    }
                    Some(_) => {}
                    None if !answered => {
                        break lost("se perdió la conexión con el servidor de señalización");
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
    Ok(ended)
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

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(120);

    /// A session that came up at `connected_at`.
    fn session(connected_at: Instant, resumable: bool) -> Progress {
        Progress { connected_at: Some(connected_at), resumable }
    }

    #[test]
    fn a_first_attempt_that_fails_is_not_retried() {
        let mut recovery = Recovery::new(Some(WINDOW));
        let failed = Progress::default();
        assert_eq!(recovery.next_attempt(&failed, Instant::now()), Err(GaveUp::NotResumable));
    }

    #[test]
    fn a_dropped_session_is_retried_only_if_the_agent_allows_it() {
        let start = Instant::now();
        let lost_at = start + Duration::from_secs(60);

        let mut recovery = Recovery::new(Some(WINDOW));
        assert_eq!(
            recovery.next_attempt(&session(start, false), lost_at),
            Err(GaveUp::NotResumable),
            "consent per session: never restarted by itself"
        );

        let mut recovery = Recovery::new(Some(WINDOW));
        assert!(recovery.next_attempt(&session(start, true), lost_at).is_ok());

        let mut disabled = Recovery::new(None);
        assert_eq!(disabled.next_attempt(&session(start, true), lost_at), Err(GaveUp::NotResumable));
    }

    #[test]
    fn retries_stop_when_the_window_runs_out() {
        let start = Instant::now();
        let lost_at = start + Duration::from_secs(60);
        let mut recovery = Recovery::new(Some(WINDOW));
        let mut now = lost_at;
        let mut attempts = 0;
        let mut progress = session(start, true);
        loop {
            match recovery.next_attempt(&progress, now) {
                Ok(delay) => {
                    assert!(delay <= RETRY_MAX.mul_f32(1.21));
                    now += delay;
                    attempts += 1;
                    progress = Progress::default(); // the agent is still unreachable
                }
                Err(gave_up) => {
                    assert_eq!(gave_up, GaveUp::OutOfTime);
                    break;
                }
            }
        }
        assert!(now <= lost_at + WINDOW, "never waits past the window");
        assert!(now >= lost_at + WINDOW - RETRY_MAX.mul_f32(1.21), "uses the whole window");
        // 1 + 2 + 4 + 8 s, then one attempt every ~10 s: well under the
        // signaling server's 20 connection attempts per minute.
        assert!((12..=20).contains(&attempts), "{attempts} attempts in two minutes");
    }

    #[test]
    fn a_recovered_session_gets_a_fresh_window_but_a_flapping_one_does_not() {
        let start = Instant::now();
        let mut recovery = Recovery::new(Some(WINDOW));
        let first_loss = start + Duration::from_secs(60);
        recovery.next_attempt(&session(start, true), first_loss).unwrap();
        let deadline = recovery.until.unwrap();
        assert_eq!(deadline, first_loss + WINDOW);

        // Back for 3 s only, then lost again: still the same outage.
        let back = first_loss + Duration::from_secs(5);
        let lost_again = back + Duration::from_secs(3);
        recovery.next_attempt(&session(back, true), lost_again).unwrap();
        assert_eq!(recovery.until.unwrap(), deadline, "a flapping session does not extend the window");

        // Back for a minute: recovered. The next drop starts over.
        let back = lost_again + Duration::from_secs(5);
        let lost_later = back + Duration::from_secs(60);
        let delay = recovery.next_attempt(&session(back, true), lost_later).unwrap();
        assert_eq!(recovery.until.unwrap(), lost_later + WINDOW);
        assert!(delay <= RETRY_MIN.mul_f32(1.21), "and with the shortest delay again");
    }

    #[test]
    fn only_rejections_that_can_clear_up_are_worth_another_try() {
        assert!(matches!(rejected("device offline".into()), Ended::Lost(_)));
        assert!(matches!(rejected("busy".into()), Ended::Lost(_)));
        for reason in ["invalid credentials", "rejected by the remote user", "too many attempts", "protocol mismatch"] {
            assert!(matches!(rejected(reason.into()), Ended::Final(_)), "{reason}");
        }
    }
}
