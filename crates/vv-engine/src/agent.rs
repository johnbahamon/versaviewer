//! Agent (controlled side) session engine.
//!
//! Security model:
//! * The agent generates its own device ID and a one-time password (OTP)
//!   from the OS CSPRNG.
//! * The password never leaves either machine: viewer and agent prove it to
//!   each other with a password-authenticated key exchange that the
//!   signaling server relays but cannot read ([`crate::auth`]). The agent
//!   sends no SDP, so reveals nothing about its network, until that proof is
//!   in; and it only takes an SDP offer signed with the resulting key, so
//!   nobody can sit between the two.
//! * Failed proofs are rate limited with exponential lockout (brute-force
//!   protection): the exchange allows one password guess per attempt.
//! * [`ConsentPolicy::Prompt`] (default) asks the local user to accept every
//!   session; the OTP rotates after each session. A question nobody waits
//!   for any more (the viewer gave up, the server went away) is withdrawn,
//!   so that an answer always refers to the request that is on screen.
//! * [`ConsentPolicy::Unattended`] skips the prompt but requires a
//!   fixed password configured by the machine's owner.
//! * Only one session at a time. While it is active the app is told via
//!   [`AgentEvent::SessionStarted`] so it can show a visible indicator.
//! * Media and input are end-to-end encrypted by WebRTC (DTLS-SRTP/SCTP).
//! * The clipboard is shared only if configured, and then only text copied
//!   while the session lasts (see [`crate::clipboard`]). The consent request
//!   says whether it is.
//!
//! Ending: [`run_agent_until`] lets the app close the agent on purpose. A
//! viewer in session is then told goodbye, which is what tells a deliberate
//! end from a dropped connection: a viewer comes back by itself after the
//! second, never after the first.
//!
//! Availability: the agent keeps itself registered. If the signaling server
//! is unreachable or the connection drops it reconnects with backoff, under
//! the same device ID and password. A session that is already running is not
//! interrupted by that: it only needs signaling to start.

use crate::auth::{self, Party, SessionKey};
use crate::backoff::Backoff;
use crate::clipboard::{self, ClipboardSource};
use crate::credentials::{self, AttemptLimiter};
use crate::refine::Refiner;
use anyhow::{Result, anyhow};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use vv_codec::{EncodedFrame, EncoderSettings, H264Encoder};
use vv_protocol::PROTOCOL_VERSION;
use vv_protocol::control::ControlMessage;
use vv_protocol::signal::{ClientMessage, ServerMessage, rejection};
use vv_transport::{ConnectionState, Peer, PeerEvent, Role, SignalingClient, TransportConfig};

/// How often a session looks at whether the screen is still its to work on
/// (see [`ControlMessage::ScreenBlocked`]).
const SCREEN_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// How long the server may take to confirm a registration.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a viewer has to prove the password after the agent's half of
/// the key exchange. It is one message away: longer means it has gone.
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a viewer has to send its offer once accepted.
const OFFER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing the agent waits for a session to end cleanly.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a goodbye waits for the viewer to hang up in response.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum ConsentPolicy {
    /// Ask the local user for every incoming session (assisted support).
    Prompt,
    /// Accept sessions that present this fixed password (unattended access).
    Unattended { password: String },
}

/// Information shown to the local user when asking for consent.
#[derive(Debug, Clone)]
pub struct ConsentRequest {
    pub session_id: String,
    /// The session would also share the clipboard (text), so say so.
    pub shares_clipboard: bool,
    withdrawn: Arc<AtomicBool>,
}

impl ConsentRequest {
    /// True once nobody is waiting for the answer any more: the viewer gave
    /// up, or the connection to the server dropped. A prompt that is still
    /// asking should take its question off the screen and return; whatever
    /// it returns is then ignored.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Relaxed)
    }
}

/// Asks the local user whether to accept a session. Blocking; called on a
/// dedicated thread. The question can lose its point while it is on screen:
/// see [`ConsentRequest::is_withdrawn`].
pub trait ConsentPrompt: Send + Sync + 'static {
    fn ask(&self, request: &ConsentRequest) -> bool;
}

/// The engine's end of a consent question that is on screen. Letting go of
/// it without an answer, however that comes about, withdraws the question.
struct PendingConsent {
    withdrawn: Arc<AtomicBool>,
    answered: bool,
}

impl PendingConsent {
    fn new(session_id: &str, shares_clipboard: bool) -> (Self, ConsentRequest) {
        let withdrawn = Arc::new(AtomicBool::new(false));
        let request =
            ConsentRequest { session_id: session_id.to_owned(), shares_clipboard, withdrawn: withdrawn.clone() };
        (Self { withdrawn, answered: false }, request)
    }
}

impl Drop for PendingConsent {
    fn drop(&mut self) {
        if !self.answered {
            self.withdrawn.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Registered with the server; show these credentials to the user.
    /// Emitted again after every reconnection.
    Ready { device_id: String, password: String },
    /// Not reachable for new sessions: the signaling server cannot be reached
    /// or the connection dropped. The agent tries again in `retry_in`.
    Offline { reason: String, retry_in: Duration },
    /// A remote session is now active (show a visible indicator!).
    /// `ender` lets the person at this device end just this session.
    SessionStarted { session_id: String, ender: SessionEnder },
    SessionEnded { session_id: String, reason: String },
    /// The one-time password changed (after each session in Prompt mode).
    PasswordChanged { password: String },
    Rejected { reason: String },
}

pub struct AgentConfig {
    pub signaling_url: String,
    pub device_id: Option<String>,
    pub transport: TransportConfig,
    pub encoder: EncoderSettings,
    pub display: Option<usize>,
    pub consent: ConsentPolicy,
    pub video: VideoOptions,
    /// Clipboard to share with the viewer during a session; `None` shares none.
    pub clipboard: Option<ClipboardSource>,
}

type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Ends one session from this side. The viewer is told goodbye, so it does
/// not come back by itself; the agent stays available for the next session.
#[derive(Debug, Clone)]
pub struct SessionEnder(watch::Sender<Stop>);

impl SessionEnder {
    pub fn end(&self) {
        // Fails only if the session is already over.
        let _ = self.0.send(Stop::Local);
    }
}

/// Tells a running session to end, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    No,
    /// The other side is gone or has ended it: just clean up.
    Remote,
    /// This device is ending it on purpose: say goodbye to the viewer first.
    Local,
}

enum Phase {
    Idle,
    /// Our half of the key exchange is out; the viewer has until `deadline`
    /// to prove that it knows the password.
    AwaitingProof { session_id: String, key: SessionKey, deadline: tokio::time::Instant },
    /// Password proved; waiting for the local user's decision.
    AwaitingConsent { session_id: String, key: SessionKey, pending: PendingConsent },
    /// Accepted; the viewer's signed SDP offer is due by `deadline`.
    AwaitingOffer { session_id: String, key: SessionKey, deadline: tokio::time::Instant },
    Active {
        session_id: String,
        stop: watch::Sender<Stop>,
        /// The viewer's ICE candidates, relayed to the session task.
        candidates: mpsc::UnboundedSender<String>,
    },
}

impl Phase {
    fn session_id(&self) -> Option<&str> {
        match self {
            Phase::Idle => None,
            Phase::AwaitingProof { session_id, .. }
            | Phase::AwaitingConsent { session_id, .. }
            | Phase::AwaitingOffer { session_id, .. }
            | Phase::Active { session_id, .. } => Some(session_id),
        }
    }

    /// When the step that only the viewer can take is overdue.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        match self {
            Phase::AwaitingProof { deadline, .. } | Phase::AwaitingOffer { deadline, .. } => {
                Some(*deadline)
            }
            _ => None,
        }
    }
}

/// Connection to the signaling server.
enum Link {
    Down,
    /// Connected and `Register` sent; the server has until `deadline` to confirm.
    Registering { client: SignalingClient, deadline: tokio::time::Instant },
    Up(SignalingClient),
}

impl Link {
    /// Sends if connected. A failed send needs no handling here: it means the
    /// connection is going away, which the receive side reports.
    fn send(&self, msg: ClientMessage) {
        if let Link::Registering { client, .. } | Link::Up(client) = self
            && client.send(msg).is_err()
        {
            tracing::debug!("signaling message dropped: connection closing");
        }
    }

    /// Next server message; `None` when the connection is lost. Never
    /// resolves while down.
    async fn recv(&mut self) -> Option<ServerMessage> {
        match self {
            Link::Registering { client, .. } | Link::Up(client) => client.recv().await,
            Link::Down => std::future::pending().await,
        }
    }
}

/// Runs the agent. It stays registered with the signaling server for as long
/// as the process lives, reconnecting by itself, so this only returns on an
/// error that retrying cannot fix (bad configuration).
pub async fn run_agent(
    config: AgentConfig,
    prompt: Arc<dyn ConsentPrompt>,
    on_event: impl Fn(AgentEvent) + Send + Sync + 'static,
) -> Result<()> {
    run_agent_until(config, prompt, on_event, std::future::pending()).await
}

/// Like [`run_agent`], until `shutdown` completes. The agent then ends on
/// purpose: a viewer in session gets a goodbye (so it does not try to come
/// back), a pending request is turned down, and `Ok` is returned.
pub async fn run_agent_until(
    config: AgentConfig,
    prompt: Arc<dyn ConsentPrompt>,
    on_event: impl Fn(AgentEvent) + Send + Sync + 'static,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    let on_event: EventSink = Arc::new(on_event);
    if let ConsentPolicy::Unattended { password } = &config.consent {
        anyhow::ensure!(
            password.chars().count() >= 8,
            "unattended password must have at least 8 characters"
        );
    }
    let device_id = match &config.device_id {
        Some(id) => id.clone(),
        None => credentials::generate_device_id()?,
    };
    let mut password = match &config.consent {
        ConsentPolicy::Prompt => credentials::generate_password()?,
        ConsentPolicy::Unattended { password } => password.clone(),
    };

    let (consent_tx, mut consent_rx) = mpsc::unbounded_channel::<(String, bool)>();
    let (ended_tx, mut ended_rx) = mpsc::unbounded_channel::<(String, String)>();
    // Session tasks send their signaling messages through this loop instead
    // of holding a connection, so they outlive the one they started on.
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let mut limiter = AttemptLimiter::default();
    let mut phase = Phase::Idle;
    let config = Arc::new(config);

    let mut link = Link::Down;
    let mut backoff = Backoff::new(RECONNECT_MIN, RECONNECT_MAX);
    let mut next_attempt = tokio::time::Instant::now();

    loop {
        let is_down = matches!(link, Link::Down);
        let register_deadline = match &link {
            Link::Registering { deadline, .. } => Some(*deadline),
            _ => None,
        };
        let step_deadline = phase.deadline();
        // Set by the branches below when the connection has to be given up.
        let mut lost: Option<String> = None;

        tokio::select! {
            _ = &mut shutdown => break,
            _ = tokio::time::sleep_until(next_attempt), if is_down => {
                // Awaited in place: while down there is nothing else urgent
                // for this loop, and a running session has its own task.
                match SignalingClient::connect(&config.signaling_url).await {
                    Ok(client) => {
                        let _ = client.send(ClientMessage::Register {
                            device_id: device_id.clone(),
                            protocol: PROTOCOL_VERSION,
                        });
                        let deadline = tokio::time::Instant::now() + REGISTER_TIMEOUT;
                        link = Link::Registering { client, deadline };
                    }
                    Err(e) if e.is_retryable() => lost = Some(e.to_string()),
                    Err(e) => return Err(e.into()),
                }
            }
            _ = tokio::time::sleep_until(register_deadline.unwrap_or(next_attempt)),
                if register_deadline.is_some() =>
            {
                lost = Some("the server did not confirm the registration".into());
            }
            _ = tokio::time::sleep_until(step_deadline.unwrap_or(next_attempt)),
                if step_deadline.is_some() =>
            {
                // The viewer went quiet half-way through setting the session
                // up: free the agent for the next request.
                match std::mem::replace(&mut phase, Phase::Idle) {
                    Phase::AwaitingProof { session_id, .. } => link.send(ClientMessage::Reject {
                        session_id,
                        reason: "timeout".into(),
                    }),
                    Phase::AwaitingOffer { session_id, .. } => {
                        link.send(ClientMessage::Hangup { session_id });
                    }
                    other => phase = other,
                }
            }
            msg = link.recv() => {
                let Some(msg) = msg else {
                    let lost = Some("signaling connection lost".to_owned());
                    go_offline(&mut link, &mut phase, &mut backoff, &mut next_attempt, lost, &on_event);
                    continue;
                };
                match msg {
                    ServerMessage::Registered { device_id } => {
                        link = match std::mem::replace(&mut link, Link::Down) {
                            Link::Registering { client, .. } | Link::Up(client) => Link::Up(client),
                            Link::Down => Link::Down,
                        };
                        backoff.reset();
                        on_event(AgentEvent::Ready { device_id, password: password.clone() });
                    }
                    ServerMessage::ConnectRequest { session_id, hello } => {
                        let reject = |reason: &str| ClientMessage::Reject {
                            session_id: session_id.clone(),
                            reason: reason.to_owned(),
                        };
                        if !matches!(phase, Phase::Idle) {
                            link.send(reject(rejection::BUSY));
                        } else if let Some(wait) = limiter.locked(Instant::now()) {
                            link.send(reject(&format!(
                                "too many failed attempts, retry in {}s", wait.as_secs() + 1
                            )));
                        } else {
                            // Answering gives nothing away: not the password,
                            // and nothing about this machine's network (the
                            // SDP only follows a valid proof).
                            match auth::respond(&password, &device_id, &hello) {
                                Ok((key, challenge)) => {
                                    link.send(ClientMessage::Challenge {
                                        session_id: session_id.clone(),
                                        challenge,
                                    });
                                    let deadline = tokio::time::Instant::now() + PROOF_TIMEOUT;
                                    phase = Phase::AwaitingProof { session_id, key, deadline };
                                }
                                Err(e) => {
                                    tracing::debug!("malformed connection request: {e:#}");
                                    link.send(reject("invalid request"));
                                }
                            }
                        }
                    }
                    ServerMessage::Proof { session_id, proof } => {
                        let key = match &phase {
                            Phase::AwaitingProof { session_id: expected, key, .. }
                                if *expected == session_id => key.clone(),
                            _ => {
                                tracing::debug!("unexpected proof ignored");
                                continue;
                            }
                        };
                        if !key.verify_proof(Party::Viewer, &session_id, &proof) {
                            limiter.record_failure(Instant::now());
                            tracing::warn!(%session_id, "connection attempt with wrong password");
                            on_event(AgentEvent::Rejected { reason: "wrong password".into() });
                            link.send(ClientMessage::Reject {
                                session_id,
                                reason: "invalid credentials".into(),
                            });
                            phase = Phase::Idle;
                            continue;
                        }
                        limiter.record_success();
                        match &config.consent {
                            ConsentPolicy::Unattended { .. } => {
                                link.send(ClientMessage::Accept {
                                    proof: key.proof(Party::Agent, &session_id),
                                    session_id: session_id.clone(),
                                });
                                let deadline = tokio::time::Instant::now() + OFFER_TIMEOUT;
                                phase = Phase::AwaitingOffer { session_id, key, deadline };
                            }
                            ConsentPolicy::Prompt => {
                                let prompt = prompt.clone();
                                let tx = consent_tx.clone();
                                let (pending, request) =
                                    PendingConsent::new(&session_id, config.clipboard.is_some());
                                tokio::task::spawn_blocking(move || {
                                    let accepted = prompt.ask(&request);
                                    let _ = tx.send((request.session_id, accepted));
                                });
                                phase = Phase::AwaitingConsent { session_id, key, pending };
                            }
                        }
                    }
                    ServerMessage::Sdp { session_id, sdp, mac } => {
                        let key = match &phase {
                            Phase::AwaitingOffer { session_id: expected, key, .. }
                                if *expected == session_id => key.clone(),
                            _ => {
                                tracing::warn!("unexpected SDP ignored");
                                continue;
                            }
                        };
                        // The offer names the viewer's DTLS certificate. One
                        // that is not signed with the session key could be
                        // someone in between naming their own.
                        if !key.verify_sdp(Party::Viewer, &session_id, &sdp, &mac) {
                            tracing::warn!(%session_id, "SDP offer not signed with the session key: refused");
                            link.send(ClientMessage::Hangup { session_id });
                            phase = Phase::Idle;
                            continue;
                        }
                        let (stop_tx, stop_rx) = watch::channel(Stop::No);
                        let (candidates_tx, candidates_rx) = mpsc::unbounded_channel();
                        let outbound = outbound_tx.clone();
                        let ended = ended_tx.clone();
                        let cfg = config.clone();
                        let id = session_id.clone();
                        tokio::spawn(async move {
                            let run = run_session(&cfg, &id, &sdp, &key, &outbound, stop_rx, candidates_rx);
                            let reason = match run.await {
                                Ok(reason) => reason,
                                Err(e) => format!("error: {e:#}"),
                            };
                            let _ = outbound.send(ClientMessage::Hangup { session_id: id.clone() });
                            let _ = ended.send((id, reason));
                        });
                        on_event(AgentEvent::SessionStarted {
                            session_id: session_id.clone(),
                            ender: SessionEnder(stop_tx.clone()),
                        });
                        phase = Phase::Active { session_id, stop: stop_tx, candidates: candidates_tx };
                    }
                    ServerMessage::Candidate { session_id, candidate } => match &phase {
                        Phase::Active { session_id: active, candidates, .. } if *active == session_id => {
                            let _ = candidates.send(candidate);
                        }
                        _ => tracing::debug!("ICE candidate for unknown session ignored"),
                    },
                    ServerMessage::Hangup { session_id } => {
                        if phase.session_id() == Some(session_id.as_str()) {
                            match &phase {
                                Phase::Active { stop, .. } => { let _ = stop.send(Stop::Remote); }
                                _ => phase = Phase::Idle,
                            }
                        }
                    }
                    ServerMessage::Error { message } if register_deadline.is_some() => {
                        lost = Some(format!("the server refused the registration: {message}"));
                    }
                    ServerMessage::Error { message } => tracing::warn!("server error: {message}"),
                    other => tracing::debug!("ignored server message: {other:?}"),
                }
            }
            Some(msg) = outbound_rx.recv() => link.send(msg),
            Some((session_id, accepted)) = consent_rx.recv() => {
                let key = match &mut phase {
                    Phase::AwaitingConsent { session_id: s, key, pending } if *s == session_id => {
                        pending.answered = true;
                        key.clone()
                    }
                    // The viewer gave up (or the connection dropped) meanwhile,
                    // which also took the question off the screen.
                    _ => continue,
                };
                if accepted {
                    link.send(ClientMessage::Accept {
                        proof: key.proof(Party::Agent, &session_id),
                        session_id: session_id.clone(),
                    });
                    let deadline = tokio::time::Instant::now() + OFFER_TIMEOUT;
                    phase = Phase::AwaitingOffer { session_id, key, deadline };
                } else {
                    link.send(ClientMessage::Reject {
                        session_id,
                        reason: "rejected by the remote user".into(),
                    });
                    phase = Phase::Idle;
                }
            }
            Some((session_id, reason)) = ended_rx.recv() => {
                on_event(AgentEvent::SessionEnded { session_id, reason });
                phase = Phase::Idle;
                if matches!(config.consent, ConsentPolicy::Prompt) {
                    password = credentials::generate_password()?;
                    on_event(AgentEvent::PasswordChanged { password: password.clone() });
                }
            }
        }

        go_offline(&mut link, &mut phase, &mut backoff, &mut next_attempt, lost, &on_event);
    }

    // Closing on purpose: whoever is on the other side is told, instead of
    // being left to find out from a dead connection.
    match std::mem::replace(&mut phase, Phase::Idle) {
        Phase::Idle => {}
        Phase::AwaitingProof { session_id, .. } | Phase::AwaitingConsent { session_id, .. } => {
            link.send(ClientMessage::Reject {
                session_id,
                reason: "the remote device is closing".into(),
            });
        }
        Phase::AwaitingOffer { session_id, .. } => link.send(ClientMessage::Hangup { session_id }),
        Phase::Active { stop, .. } => {
            let _ = stop.send(Stop::Local);
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, ended_rx.recv()).await {
                Ok(Some((session_id, reason))) => {
                    on_event(AgentEvent::SessionEnded { session_id, reason });
                }
                _ => tracing::warn!("the session did not end in time; closing anyway"),
            }
            // The session's own hangup for the server.
            while let Ok(msg) = outbound_rx.try_recv() {
                link.send(msg);
            }
        }
    }
    // Give the WebSocket writer a moment to flush.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Drops the signaling connection (if `lost` says why) and schedules the next
/// attempt. A session that is already running keeps going: media and input
/// are peer-to-peer. One still being set up cannot complete without the
/// server, so it is forgotten.
fn go_offline(
    link: &mut Link,
    phase: &mut Phase,
    backoff: &mut Backoff,
    next_attempt: &mut tokio::time::Instant,
    lost: Option<String>,
    on_event: &EventSink,
) {
    let Some(reason) = lost else { return };
    *link = Link::Down;
    if !matches!(phase, Phase::Active { .. }) {
        *phase = Phase::Idle;
    }
    let retry_in = backoff.next_delay();
    *next_attempt = tokio::time::Instant::now() + retry_in;
    // The event is what the app shows; logging it as a warning too would
    // print every retry twice.
    tracing::debug!("signaling unavailable ({reason}); retrying in {:.0?}", retry_in);
    on_event(AgentEvent::Offline { reason, retry_in });
}

/// Runs one accepted session to completion. Returns the end reason.
async fn run_session(
    config: &AgentConfig,
    session_id: &str,
    offer: &str,
    key: &SessionKey,
    signaling: &mpsc::UnboundedSender<ClientMessage>,
    stop: watch::Receiver<Stop>,
    remote_candidates: mpsc::UnboundedReceiver<String>,
) -> Result<String> {
    let (mut peer, events) = Peer::new(Role::Agent, &config.transport).await?;
    let result = drive_session(
        config,
        session_id,
        offer,
        key,
        signaling,
        &mut peer,
        events,
        stop,
        remote_candidates,
    )
    .await;
    peer.close().await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn drive_session(
    config: &AgentConfig,
    session_id: &str,
    offer: &str,
    key: &SessionKey,
    signaling: &mpsc::UnboundedSender<ClientMessage>,
    peer: &mut Peer,
    mut events: mpsc::UnboundedReceiver<PeerEvent>,
    mut stop: watch::Receiver<Stop>,
    mut remote_candidates: mpsc::UnboundedReceiver<String>,
) -> Result<String> {
    // Answer first, start capturing after: the ICE/DTLS handshake then runs
    // while the video pipeline initialises instead of waiting behind it.
    let answer = peer.answer_offer(offer).await?;
    // Signed: the answer names this agent's DTLS certificate, and the viewer
    // only trusts it coming from whoever proved the password.
    let _ = signaling.send(ClientMessage::Sdp {
        mac: key.sign_sdp(Party::Agent, session_id, &answer),
        session_id: session_id.to_owned(),
        sdp: answer,
    });

    let (input_tx, input_thread) = spawn_input(config.display)?;

    let stop_capture = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(true));
    // Video is only encoded/sent once DTLS-SRTP is up; before that every RTP
    // packet would be dropped by the stack (and logged).
    let connected = Arc::new(AtomicBool::new(false));
    let (frames_tx, mut frames_rx) = mpsc::channel::<(EncodedFrame, Duration)>(2);
    let (dims_tx, mut dims_rx) = tokio::sync::oneshot::channel();
    let capture = spawn_video(
        config.display,
        config.encoder,
        config.video,
        frames_tx,
        keyframe.clone(),
        connected.clone(),
        stop_capture.clone(),
        dims_tx,
    );

    // Encoded size, once the video pipeline is up. The viewer is told as soon
    // as both this and the control channel exist, whichever comes last.
    let mut screen: Option<(u32, u32)> = None;
    let mut control_open = false;
    let mut frames_open = true;
    // Started when the control channel opens: only from then on can a copy
    // reach the viewer.
    let mut shared_clipboard: Option<clipboard::Worker> = None;
    let (copied_tx, mut copied_rx) = mpsc::unbounded_channel::<String>();
    // The system may put a screen of its own in front (an elevation prompt,
    // the sign-in screen) that this process cannot capture or control. The
    // session goes on, and the viewer is told why its picture stands still.
    let mut screen_blocked = false;
    let mut screen_check = tokio::time::interval(SCREEN_CHECK_INTERVAL);
    screen_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let reason = loop {
        tokio::select! {
            _ = screen_check.tick() => {
                let blocked = !vv_desktop::reachable();
                if blocked != screen_blocked {
                    screen_blocked = blocked;
                    if blocked {
                        tracing::info!("the system is showing a protected screen: nothing to capture or control until it is dismissed");
                    } else {
                        tracing::info!("the screen is back");
                        // The picture the viewer kept is from before.
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    if control_open {
                        let _ = peer.send_control(&ControlMessage::ScreenBlocked { blocked }).await;
                    }
                }
            }
            _ = stop.changed() => {
                let why = *stop.borrow();
                if why != Stop::Local {
                    break "ended by viewer".to_string();
                }
                let _ = peer.send_control(&ControlMessage::Bye).await;
                // The viewer hangs up as soon as it reads the goodbye. Waiting
                // for that is how we know it arrived before the connection
                // is torn down (a goodbye that is lost looks like a drop).
                let hung_up = async {
                    loop {
                        match events.recv().await {
                            None
                            | Some(PeerEvent::ControlClosed)
                            | Some(PeerEvent::State(ConnectionState::Closed | ConnectionState::Failed)) => break,
                            Some(_) => {}
                        }
                    }
                };
                if tokio::time::timeout(GOODBYE_TIMEOUT, hung_up).await.is_err() {
                    tracing::debug!("the viewer did not hang up after the goodbye");
                }
                break "ended on this device".to_string();
            }
            dims = &mut dims_rx, if screen.is_none() => match dims {
                Ok(Ok((width, height))) => {
                    screen = Some((width, height));
                    if control_open {
                        let _ = peer.send_control(&ControlMessage::ScreenInfo { width, height }).await;
                    }
                }
                Ok(Err(e)) => break format!("error: {e:#}"),
                Err(_) => break "error: capture thread died".to_string(),
            },
            Some(candidate) = remote_candidates.recv() => {
                if let Err(e) = peer.add_remote_candidate(&candidate).await {
                    tracing::warn!("remote ICE candidate ignored: {e:#}");
                }
            }
            Some(text) = copied_rx.recv() => {
                if let Err(e) = peer.send_control(&ControlMessage::Clipboard { text }).await {
                    tracing::warn!("clipboard text not sent: {e:#}");
                }
            }
            frame = frames_rx.recv(), if frames_open => {
                let Some((frame, duration)) = frame else {
                    if screen.is_none() {
                        // The pipeline never started: its error arrives on `dims_rx`.
                        frames_open = false;
                        continue;
                    }
                    break "screen capture stopped".to_string();
                };
                if !connected.load(Ordering::Relaxed) {
                    continue; // encoded before the handshake finished; IDR follows on connect
                }
                if let Err(e) = peer.send_video_frame(frame.data, duration).await {
                    tracing::debug!("video send failed: {e}");
                }
            }
            evt = events.recv() => {
                let Some(evt) = evt else { break "connection closed".to_string() };
                match evt {
                    PeerEvent::LocalCandidate(candidate) => {
                        let _ = signaling.send(ClientMessage::Candidate {
                            session_id: session_id.to_owned(),
                            candidate,
                        });
                    }
                    PeerEvent::State(ConnectionState::Connected) => {
                        tracing::info!("session {session_id}: peer connected");
                        keyframe.store(true, Ordering::Relaxed);
                        connected.store(true, Ordering::Relaxed);
                    }
                    PeerEvent::State(s @ (ConnectionState::Failed | ConnectionState::Closed)) => {
                        break format!("connection {s}");
                    }
                    PeerEvent::ControlOpen => {
                        control_open = true;
                        // Unattended access: the same password opens the next
                        // session too, so the viewer may come back by itself
                        // after a drop. With consent per session it may not.
                        let reconnect = matches!(config.consent, ConsentPolicy::Unattended { .. });
                        let _ = peer.send_control(&ControlMessage::SessionInfo { reconnect }).await;
                        if let Some((width, height)) = screen {
                            let _ = peer.send_control(&ControlMessage::ScreenInfo { width, height }).await;
                        }
                        if screen_blocked {
                            let _ = peer.send_control(&ControlMessage::ScreenBlocked { blocked: true }).await;
                        }
                        if shared_clipboard.is_none()
                            && let Some(source) = &config.clipboard
                        {
                            shared_clipboard = Some(clipboard::Worker::spawn(
                                source.clone(),
                                clipboard::Mode::Watch,
                                copied_tx.clone(),
                            ));
                        }
                    }
                    PeerEvent::ControlClosed => break "control channel closed".to_string(),
                    PeerEvent::Control(ControlMessage::RequestKeyframe) => {
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    PeerEvent::Control(ControlMessage::Bye) => break "ended by viewer".to_string(),
                    PeerEvent::Control(ControlMessage::Clipboard { text }) => match &shared_clipboard {
                        Some(clipboard) => clipboard.remote(text),
                        None => tracing::debug!("clipboard text ignored: sharing is off"),
                    },
                    PeerEvent::Control(msg) => {
                        if input_tx.send(msg).is_err() {
                            break "input thread stopped".to_string();
                        }
                    }
                    _ => {}
                }
            }
        }
    };

    stop_capture.store(true, Ordering::Relaxed);
    drop(frames_rx);
    drop(input_tx); // input thread releases held keys and exits
    let clipboard_thread = shared_clipboard.map(clipboard::Worker::stop);
    peer.close().await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture.join();
        let _ = input_thread.join();
        if let Some(thread) = clipboard_thread {
            let _ = thread.join();
        }
    })
    .await;
    Ok(reason)
}

/// Latest-frame mailbox between the capture and encode threads. Holding at
/// most one frame means the encoder always works on the freshest screen
/// state; a frame it had no time for is simply replaced (raw frames can be
/// dropped freely — only *encoded* frames form a reference chain).
struct Mailbox {
    slot: Mutex<Option<vv_capture::Frame>>,
    ready: Condvar,
}

impl Mailbox {
    fn put(&self, frame: vv_capture::Frame) -> Option<vv_capture::Frame> {
        let old = self.slot.lock().expect("mailbox poisoned").replace(frame);
        self.ready.notify_one();
        old
    }

    fn take(&self, timeout: Duration) -> Option<vv_capture::Frame> {
        let guard = self.slot.lock().expect("mailbox poisoned");
        let (mut guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |s| s.is_none())
            .expect("mailbox poisoned");
        guard.take()
    }
}

/// Capture-side counters read by the encoder thread's stats.
#[derive(Default)]
struct CaptureCounters {
    busy_us: AtomicU64,
    frames: AtomicU64,
}

/// Where the session's encoded video comes from.
#[derive(Debug, Clone, Copy)]
pub struct VideoOptions {
    /// Try the GPU pipeline first (Windows: GPU scaling + hardware encoder).
    pub gpu: bool,
    pub encoder: vv_gpu::EncoderChoice,
}

impl Default for VideoOptions {
    fn default() -> Self {
        Self { gpu: true, encoder: vv_gpu::EncoderChoice::Auto }
    }
}

/// Starts the video thread: the GPU pipeline when available, otherwise (or
/// if it fails mid-session) the CPU pipeline.
#[allow(clippy::too_many_arguments)]
fn spawn_video(
    display: Option<usize>,
    settings: EncoderSettings,
    options: VideoOptions,
    frames: mpsc::Sender<(EncodedFrame, Duration)>,
    keyframe: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    dims: tokio::sync::oneshot::Sender<Result<(u32, u32)>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("vv-video".into())
        .spawn(move || {
            let mut dims = Some(dims);
            // With a protected screen in front (see `SCREEN_CHECK_INTERVAL`)
            // nothing can be opened yet. The session is told and waits;
            // choosing a pipeline now would only pick the wrong one.
            while !vv_desktop::reachable() {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(SCREEN_CHECK_INTERVAL / 2);
            }
            if options.gpu {
                match vv_gpu::GpuPipeline::open(display, settings, options.encoder) {
                    Ok(pipeline) => {
                        let info = pipeline.info().clone();
                        tracing::info!(
                            backend = "gpu",
                            adapter = %info.adapter,
                            encoder = %info.encoder,
                            source = format!("{}x{}", info.source.0, info.source.1),
                            encoded = format!("{}x{}", info.encoded.0, info.encoded.1),
                            "video pipeline ready"
                        );
                        if let Some(d) = dims.take() {
                            let _ = d.send(Ok(info.encoded));
                        }
                        match run_gpu_pipeline(pipeline, settings, &frames, &keyframe, &connected, &stop) {
                            Ok(()) => return,
                            Err(e) => tracing::warn!("GPU video pipeline failed, switching to CPU: {e:#}"),
                        }
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    Err(e) => tracing::info!("GPU video pipeline unavailable, using CPU: {e:#}"),
                }
            }
            run_cpu_pipeline(display, settings, frames, keyframe, connected, stop, dims);
        })
        .expect("spawning video thread")
}

/// GPU pipeline loop. Returns `Ok` when the session ends, `Err` if the
/// pipeline broke (the caller falls back to the CPU pipeline).
fn run_gpu_pipeline(
    mut pipeline: vv_gpu::GpuPipeline,
    settings: EncoderSettings,
    frames: &mpsc::Sender<(EncodedFrame, Duration)>,
    keyframe: &AtomicBool,
    connected: &AtomicBool,
    stop: &AtomicBool,
) -> Result<()> {
    let interval = Duration::from_secs_f32(1.0 / settings.max_fps.max(1.0));
    let mut last_encode = Instant::now() - interval;
    let mut failures = 0u32;
    let mut stats = GpuStats::new();
    while !stop.load(Ordering::Relaxed) {
        if let Some(rest) = interval.checked_sub(last_encode.elapsed()) {
            std::thread::sleep(rest);
        }
        if !connected.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let want_keyframe = keyframe.swap(false, Ordering::Relaxed);
        if want_keyframe {
            pipeline.request_keyframe();
        }
        let started = Instant::now();
        let produced = match pipeline.poll(Duration::from_millis(100), want_keyframe) {
            Ok(p) => {
                failures = 0;
                p
            }
            Err(e) => {
                failures += 1;
                tracing::warn!("GPU pipeline error ({failures}/3): {e:#}");
                if failures >= 3 {
                    return Err(e);
                }
                keyframe.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if produced.is_empty() {
            // No change, or the encoder had nothing ready yet (the pipeline
            // retries pending pictures by itself on the next poll).
            continue;
        }
        let duration = started - last_encode;
        last_encode = started;
        stats.add(&pipeline.last_timings(), &produced);
        for frame in produced {
            if frames.blocking_send((frame, duration)).is_err() {
                return Ok(());
            }
        }
        stats.maybe_log(&pipeline);
    }
    Ok(())
}

struct GpuStats {
    since: Instant,
    frames: u32,
    bytes: usize,
    capture: Duration,
    readback: Duration,
    encode: Duration,
}

impl GpuStats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            capture: Duration::ZERO,
            readback: Duration::ZERO,
            encode: Duration::ZERO,
        }
    }

    fn add(&mut self, t: &vv_gpu::GpuTimings, frames: &[EncodedFrame]) {
        self.frames += frames.len() as u32;
        self.bytes += frames.iter().map(|f| f.data.len()).sum::<usize>();
        self.capture += t.capture;
        self.readback += t.readback;
        self.encode += t.encode;
    }

    fn maybe_log(&mut self, pipeline: &vv_gpu::GpuPipeline) {
        let secs = self.since.elapsed().as_secs_f32();
        if secs < 5.0 {
            return;
        }
        let per = |d: Duration| d.as_secs_f32() * 1000.0 / self.frames.max(1) as f32;
        let info = pipeline.info();
        tracing::info!(
            fps = format!("{:.1}", self.frames as f32 / secs),
            kbps = format!("{:.0}", self.bytes as f32 * 8.0 / 1000.0 / secs),
            capture_ms = format!("{:.1}", per(self.capture)),
            readback_ms = format!("{:.1}", per(self.readback)),
            encode_ms = format!("{:.1}", per(self.encode)),
            res = format!("{}x{}->{}x{}", info.source.0, info.source.1, info.encoded.0, info.encoded.1),
            encoder = %info.encoder,
            "stream stats (gpu)"
        );
        *self = Self::new();
    }
}

/// CPU pipeline: a capture thread and an encode thread (this one) running in
/// parallel, so frame N+1 is captured while frame N is being encoded.
///
/// Change-driven: nothing new is captured while the screen is still. The
/// encoder keeps the last frame to answer keyframe requests, to re-send the
/// final state if rate control skipped it, and to sharpen a picture that
/// came out coarse and then stopped changing (see [`Refiner`]).
fn run_cpu_pipeline(
    display: Option<usize>,
    settings: EncoderSettings,
    frames: mpsc::Sender<(EncodedFrame, Duration)>,
    keyframe: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    dims: Option<tokio::sync::oneshot::Sender<Result<(u32, u32)>>>,
) {
    let interval = Duration::from_secs_f32(1.0 / settings.max_fps.max(1.0));
    let mailbox = Arc::new(Mailbox { slot: Mutex::new(None), ready: Condvar::new() });
    let counters = Arc::new(CaptureCounters::default());
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<&'static str>>();

    let capture_thread = {
        let (mailbox, counters, stop) = (mailbox.clone(), counters.clone(), stop.clone());
        std::thread::Builder::new()
            .name("vv-capture".into())
            .spawn(move || {
                capture_loop(display, interval, &mailbox, &counters, &recycle_rx, &stop, init_tx)
            })
            .expect("spawning capture thread")
    };

    let init = (|| -> Result<_> {
        let backend = init_rx.recv().map_err(|_| anyhow!("capture thread died"))??;
        // The first picture can take as long as the screen takes to have
        // one: a display that is asleep, or a protected screen that came up
        // just now, show nothing yet. That is a wait, not a failure.
        let asked = Instant::now();
        let mut said_so = false;
        let first = loop {
            if let Some(frame) = mailbox.take(Duration::from_millis(250)) {
                break frame;
            }
            if stop.load(Ordering::Relaxed) {
                return Err(anyhow!("the session ended before the screen showed anything"));
            }
            if !said_so && asked.elapsed() >= Duration::from_secs(3) {
                said_so = true;
                tracing::info!("the screen has shown nothing yet (display asleep?); waiting for its first picture");
            }
        };
        let encoder = H264Encoder::new(first.width, first.height, settings)?;
        Ok((backend, encoder, first))
    })();
    let (backend, mut encoder, mut last) = match init {
        Ok(v) => {
            if let Some(dims) = dims {
                let _ = dims.send(Ok(v.1.dimensions()));
            }
            v
        }
        Err(e) => {
            match dims {
                Some(dims) => {
                    let _ = dims.send(Err(e));
                }
                None => tracing::error!("CPU video pipeline failed: {e:#}"),
            }
            stop.store(true, Ordering::Relaxed);
            let _ = capture_thread.join();
            return;
        }
    };
    tracing::info!(
        backend,
        source = format!("{}x{}", last.width, last.height),
        encoded = format!("{}x{}", encoder.dimensions().0, encoder.dimensions().1),
        "video pipeline ready"
    );

    let mut last_encode = Instant::now() - interval;
    let mut fresh = true; // `last` has not been sent yet
    let mut needs_refresh = false; // last encode was skipped by rate control
    // The picture in `last`, or a keyframe of it, has yet to come out of the
    // encoder for the first time.
    let mut unsent = true;
    let mut refiner = Refiner::default();
    let mut stats = Stats::new();
    while !stop.load(Ordering::Relaxed) {
        if let Some(rest) = interval.checked_sub(last_encode.elapsed()) {
            std::thread::sleep(rest);
        }
        let want_keyframe = keyframe.swap(false, Ordering::Relaxed);
        // With a pass over the still picture due there is work to do now:
        // take a new frame if one is there, but do not wait for it.
        let wait = if refiner.wants_pass() { Duration::ZERO } else { Duration::from_millis(100) };
        match mailbox.take(wait) {
            Some(f) => {
                let old = std::mem::replace(&mut last, f);
                let _ = recycle_tx.send(old.data);
                fresh = true;
            }
            None if !(want_keyframe || needs_refresh || fresh || refiner.wants_pass()) => continue,
            None => {}
        }
        if !connected.load(Ordering::Relaxed) {
            // Nothing can be sent yet: keep the newest frame and the
            // keyframe request for when the connection is up.
            if want_keyframe {
                keyframe.store(true, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if encoder.source_dimensions() != (last.width, last.height) {
            match H264Encoder::new(last.width, last.height, settings) {
                Ok(e) => {
                    tracing::info!(
                        source = format!("{}x{}", last.width, last.height),
                        "display resolution changed; encoder recreated"
                    );
                    encoder = e;
                }
                Err(e) => {
                    tracing::error!("recreating encoder: {e:#}");
                    break;
                }
            }
        }
        if want_keyframe {
            encoder.request_keyframe();
        }
        unsent |= fresh || want_keyframe;
        let image = vv_codec::RawImage {
            data: &last.data,
            width: last.width,
            height: last.height,
            stride: last.stride,
            order: match last.format {
                vv_capture::PixelFormat::Rgba8 => vv_codec::PixelOrder::Rgba,
                vv_capture::PixelFormat::Bgra8 => vv_codec::PixelOrder::Bgra,
            },
        };
        let started = Instant::now();
        let encoded = encoder.encode(&image);
        let duration = started - last_encode;
        last_encode = started;
        fresh = false;
        let t = encoder.last_timings();
        stats.convert += t.convert;
        stats.encode += t.encode;
        match encoded {
            Ok(Some(encoded)) => {
                needs_refresh = false;
                if std::mem::take(&mut unsent) {
                    refiner.on_new_picture();
                } else {
                    refiner.on_pass(Some(encoded.data.len()));
                }
                stats.frames += 1;
                stats.bytes += encoded.data.len();
                // Blocking send = backpressure. Dropping encoded frames
                // would break the H.264 reference chain.
                if frames.blocking_send((encoded, duration)).is_err() {
                    break;
                }
            }
            Ok(None) => {
                needs_refresh = true;
                if !unsent {
                    refiner.on_pass(None);
                }
            }
            Err(e) => tracing::warn!("encode failed: {e:#}"),
        }
        stats.maybe_log(backend, &encoder, &counters);
    }
    stop.store(true, Ordering::Relaxed);
    let _ = capture_thread.join();
    tracing::info!("video pipeline stopped");
}

fn capture_loop(
    display: Option<usize>,
    interval: Duration,
    mailbox: &Mailbox,
    counters: &CaptureCounters,
    recycle: &std::sync::mpsc::Receiver<Vec<u8>>,
    stop: &AtomicBool,
    init: std::sync::mpsc::Sender<Result<&'static str>>,
) {
    let mut capturer = match vv_capture::open_capturer(display) {
        Ok(c) => {
            let _ = init.send(Ok(c.backend()));
            c
        }
        Err(e) => {
            let _ = init.send(Err(e));
            return;
        }
    };
    let mut last_capture = Instant::now() - interval;
    while !stop.load(Ordering::Relaxed) {
        // Same pacing as the encoder: polling backends would otherwise spin,
        // and DXGI simply accumulates changes while we wait.
        if let Some(rest) = interval.checked_sub(last_capture.elapsed()) {
            std::thread::sleep(rest);
        }
        while let Ok(buffer) = recycle.try_recv() {
            capturer.recycle(buffer);
        }
        let started = Instant::now();
        match capturer.next_frame(Duration::from_millis(100)) {
            Ok(Some(frame)) => {
                last_capture = started;
                counters.busy_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                counters.frames.fetch_add(1, Ordering::Relaxed);
                if let Some(dropped) = mailbox.put(frame) {
                    capturer.recycle(dropped.data);
                }
            }
            // No change. A backend that waits for one has used up its
            // timeout; one that polls returns at once, and this is what
            // keeps it to one look per frame interval.
            Ok(None) => last_capture = started,
            Err(e) => {
                tracing::warn!("capture failed: {e:#}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Per-stage timing, logged every few seconds to find bottlenecks.
struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    convert: Duration,
    encode: Duration,
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            convert: Duration::ZERO,
            encode: Duration::ZERO,
        }
    }

    fn maybe_log(&mut self, backend: &str, encoder: &H264Encoder, capture: &CaptureCounters) {
        let secs = self.since.elapsed().as_secs_f32();
        if secs < 5.0 {
            return;
        }
        let per = |d: Duration| {
            if self.frames == 0 { 0.0 } else { d.as_secs_f32() * 1000.0 / self.frames as f32 }
        };
        let (sw, sh) = encoder.source_dimensions();
        let (ew, eh) = encoder.dimensions();
        let cap_frames = capture.frames.swap(0, Ordering::Relaxed);
        let cap_us = capture.busy_us.swap(0, Ordering::Relaxed);
        tracing::info!(
            fps = format!("{:.1}", self.frames as f32 / secs),
            kbps = format!("{:.0}", self.bytes as f32 * 8.0 / 1000.0 / secs),
            captured_fps = format!("{:.1}", cap_frames as f32 / secs),
            capture_ms = format!("{:.1}", cap_us as f32 / 1000.0 / cap_frames.max(1) as f32),
            convert_ms = format!("{:.1}", per(self.convert)),
            encode_ms = format!("{:.1}", per(self.encode)),
            res = format!("{sw}x{sh}->{ew}x{eh}"),
            backend,
            "stream stats"
        );
        *self = Self::new();
    }
}

/// Input injection on a dedicated thread (injectors are thread-affine).
fn spawn_input(
    display: Option<usize>,
) -> Result<(std::sync::mpsc::Sender<ControlMessage>, std::thread::JoinHandle<()>)> {
    let displays = vv_capture::list_displays()?;
    let info = match display {
        Some(i) => displays.get(i).cloned(),
        None => displays.iter().find(|d| d.primary).or(displays.first()).cloned(),
    }
    .ok_or_else(|| anyhow!("no display to control"))?;
    let bounds = vv_input::DisplayBounds {
        x: info.x,
        y: info.y,
        width: info.width,
        height: info.height,
    };
    let (tx, rx) = std::sync::mpsc::channel::<ControlMessage>();
    let handle = std::thread::Builder::new()
        .name("vv-input".into())
        .spawn(move || {
            let mut injector = match vv_input::native_injector(bounds) {
                Ok(i) => i,
                Err(e) => {
                    // Degrade to view-only instead of ending the session.
                    tracing::error!("input injection unavailable, session is view-only: {e:#}");
                    for _ in rx {}
                    return;
                }
            };
            // A session is something whoever is at the machine must be able
            // to see, and there is nothing to capture from a display that
            // has gone to sleep.
            vv_input::wake_display();
            // Input is refused for as long as the system shows a screen of
            // its own, one event after another: say so once, not per event.
            let mut refused = 0u32;
            for msg in rx {
                match vv_input::apply(injector.as_mut(), &msg) {
                    Ok(_) if refused > 0 => {
                        tracing::info!("input injection works again ({refused} events were refused)");
                        refused = 0;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if refused == 0 {
                            tracing::warn!("input injection failed, and will stay quiet until it works again: {e:#}");
                        }
                        refused += 1;
                    }
                }
            }
            let _ = injector.release_all();
        })?;
    Ok((tx, handle))
}

/// Process-wide platform setup (DPI awareness on Windows). Call first thing in `main`.
pub fn platform_init() {
    vv_capture::platform_init();
}

/// Diagnostic report of the video capabilities of this machine (no session needed).
pub fn probe(display: Option<usize>) -> Vec<String> {
    let mut out = Vec::new();
    match vv_capture::list_displays() {
        Ok(ds) => {
            for d in ds {
                out.push(format!(
                    "Display #{}: {} {}x{} at ({},{}){}",
                    d.index, d.name, d.width, d.height, d.x, d.y,
                    if d.primary { " [primary]" } else { "" }
                ));
            }
        }
        Err(e) => out.push(format!("Displays: enumeration failed ({e:#})")),
    }
    out.extend(vv_gpu::diagnose(display));
    out
}

/// Displays available for sharing.
pub fn list_displays() -> Result<Vec<vv_capture::DisplayInfo>> {
    vv_capture::list_displays()
}
