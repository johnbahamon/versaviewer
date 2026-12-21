//! In-process stand-in for the signaling server, on 127.0.0.1: one agent,
//! one viewer, messages relayed between them.
//!
//! For self-tests and diagnostics, where a session has to run on a single
//! machine with nothing else installed. It validates nothing and limits
//! nothing (the real server does both), which is fine for a listener that
//! only this process's own agent and viewer ever connect to.

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use vv_protocol::signal::{ClientMessage, ServerMessage, rejection};

type Outbox = mpsc::UnboundedSender<ServerMessage>;

#[derive(Default)]
struct State {
    /// The registered agent: its device ID and where to send it messages.
    agent: Option<(String, Outbox)>,
    viewer: Option<Outbox>,
    session: Option<String>,
    sessions_started: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Unknown,
    Agent,
    Viewer,
}

/// A running relay. Stops when dropped.
pub struct LoopbackRelay {
    /// `ws://127.0.0.1:<port>`: what the agent and the viewer connect to.
    pub url: String,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackRelay {
    /// Starts listening on a free local port.
    pub async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.context("binding the loopback relay")?;
        let url = format!("ws://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(State::default()));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(connection(tcp, state.clone()));
            }
        });
        Ok(Self { url, task })
    }
}

impl Drop for LoopbackRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn connection(tcp: TcpStream, state: Arc<Mutex<State>>) {
    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else { return };
    let (mut sink, mut stream) = ws.split();
    let (outbox, mut outgoing) = mpsc::unbounded_channel::<ServerMessage>();
    let writer = tokio::spawn(async move {
        while let Some(msg) = outgoing.recv().await {
            let Ok(text) = vv_protocol::encode(&msg) else { continue };
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
    });

    let mut role = Role::Unknown;
    // Reading also answers the clients' keep-alive pings.
    while let Some(Ok(frame)) = stream.next().await {
        let Message::Text(text) = frame else { continue };
        let Ok(msg) = vv_protocol::decode::<ClientMessage>(&text) else { continue };
        let mut state = state.lock().expect("relay state poisoned");
        match msg {
            ClientMessage::Register { device_id, .. } => {
                role = Role::Agent;
                state.agent = Some((device_id.clone(), outbox.clone()));
                let _ = outbox.send(ServerMessage::Registered { device_id });
            }
            ClientMessage::Connect { device_id, hello, .. } => {
                let agent = state.agent.as_ref().filter(|(id, _)| *id == device_id).map(|(_, a)| a.clone());
                match agent {
                    Some(agent) => {
                        role = Role::Viewer;
                        state.sessions_started += 1;
                        let session_id = format!("loopback-{}", state.sessions_started);
                        state.session = Some(session_id.clone());
                        state.viewer = Some(outbox.clone());
                        let _ = agent.send(ServerMessage::ConnectRequest { session_id, hello });
                    }
                    None => {
                        let _ = outbox.send(ServerMessage::Rejected {
                            session_id: None,
                            reason: rejection::DEVICE_OFFLINE.into(),
                        });
                    }
                }
            }
            ClientMessage::Challenge { session_id, challenge } => {
                state.to_other(role, ServerMessage::Challenge { session_id, challenge });
            }
            ClientMessage::Proof { session_id, proof } => {
                state.to_other(role, ServerMessage::Proof { session_id, proof });
            }
            ClientMessage::Accept { session_id, proof } => {
                state.to_other(role, ServerMessage::Accepted { session_id, proof });
            }
            ClientMessage::Reject { session_id, reason } => {
                state.session = None;
                state.to_other(role, ServerMessage::Rejected { session_id: Some(session_id), reason });
            }
            ClientMessage::Sdp { session_id, sdp, mac } => {
                state.to_other(role, ServerMessage::Sdp { session_id, sdp, mac });
            }
            ClientMessage::Candidate { session_id, candidate } => {
                state.to_other(role, ServerMessage::Candidate { session_id, candidate });
            }
            ClientMessage::Hangup { session_id } => {
                state.session = None;
                state.to_other(role, ServerMessage::Hangup { session_id });
            }
        }
    }

    // Like the real server: whoever is left learns that the session is over.
    let mut state = state.lock().expect("relay state poisoned");
    if let Some(session_id) = state.session.take() {
        state.to_other(role, ServerMessage::Hangup { session_id });
    }
    match role {
        Role::Agent => state.agent = None,
        Role::Viewer => state.viewer = None,
        Role::Unknown => {}
    }
    writer.abort();
}

impl State {
    /// Relays `msg` to the peer of whoever sent it.
    fn to_other(&self, from: Role, msg: ServerMessage) {
        let other = match from {
            Role::Agent => self.viewer.as_ref(),
            Role::Viewer => self.agent.as_ref().map(|(_, agent)| agent),
            Role::Unknown => None,
        };
        if let Some(other) = other {
            let _ = other.send(msg);
        }
    }
}
