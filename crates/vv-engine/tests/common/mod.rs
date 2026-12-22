//! A scripted signaling server for engine tests: a bare WebSocket listener
//! where each test plays the server (and whoever is on the other side of it)
//! by hand, one message at a time.

#![allow(dead_code)] // each test file uses its own part of this

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use vv_engine::agent::{
    AgentConfig, AgentEvent, ConsentPolicy, ConsentPrompt, ConsentRequest, VideoOptions, run_agent,
};
use vv_engine::auth::{Party, SessionKey, ViewerAuth};
use vv_engine::{EncoderSettings, TransportConfig};
use vv_protocol::signal::{ClientMessage, ServerMessage};

pub const DEVICE_ID: &str = "123456789";
pub const PASSWORD: &str = "a-long-password";
pub const STEP: Duration = Duration::from_secs(10);

pub type Socket = WebSocketStream<TcpStream>;

pub struct NeverAsked;

impl ConsentPrompt for NeverAsked {
    fn ask(&self, _request: &ConsentRequest) -> bool {
        false
    }
}

/// An unattended agent for [`DEVICE_ID`] with [`PASSWORD`].
pub fn config(url: String) -> AgentConfig {
    AgentConfig {
        signaling_url: url,
        device_id: Some(DEVICE_ID.into()),
        transport: TransportConfig { ice_servers: vec![], ..Default::default() },
        consent: ConsentPolicy::Unattended { password: PASSWORD.into() },
        desktop: vv_engine::desktop::local(vv_engine::desktop::Options {
            display: None,
            encoder: EncoderSettings::default(),
            video: VideoOptions::default(),
            clipboard: None,
        }),
        shares_clipboard: false,
    }
}

pub fn spawn_agent(url: String) -> mpsc::UnboundedReceiver<AgentEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run_agent(config(url), Arc::new(NeverAsked), move |e| {
        let _ = tx.send(e);
    }));
    rx
}

pub async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// Accepts the next connection, whoever it is from.
pub async fn accept(listener: &TcpListener) -> Socket {
    let step = async {
        let (tcp, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(tcp).await.unwrap()
    };
    tokio::time::timeout(STEP, step).await.expect("nobody connected")
}

/// The next text frame exactly as it travelled. `None` once the other side
/// has closed the connection.
pub async fn next_text(ws: &mut Socket) -> Option<String> {
    next_text_within(ws, STEP).await
}

/// [`next_text`] for a step that is expected to take up to `patience`.
pub async fn next_text_within(ws: &mut Socket, patience: Duration) -> Option<String> {
    let step = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return Some(text.to_string()),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {} // keep-alive pings
            }
        }
    };
    tokio::time::timeout(patience, step).await.expect("nothing arrived")
}

/// The next message from the agent or viewer under test.
pub async fn next_message(ws: &mut Socket) -> Option<ClientMessage> {
    next_text(ws).await.map(|text| vv_protocol::decode(&text).unwrap())
}

pub async fn next_message_within(ws: &mut Socket, patience: Duration) -> Option<ClientMessage> {
    next_text_within(ws, patience).await.map(|text| vv_protocol::decode(&text).unwrap())
}

pub async fn reply(ws: &mut Socket, msg: ServerMessage) {
    ws.send(Message::text(vv_protocol::encode(&msg).unwrap())).await.unwrap();
}

/// Accepts the agent's next connection and returns the device ID it registers.
pub async fn accept_registration(listener: &TcpListener) -> (Socket, String) {
    let mut ws = accept(listener).await;
    match next_message(&mut ws).await {
        Some(ClientMessage::Register { device_id, protocol }) => {
            assert_eq!(protocol, vv_protocol::PROTOCOL_VERSION);
            (ws, device_id)
        }
        other => panic!("expected a registration, got {other:?}"),
    }
}

pub fn registered() -> ServerMessage {
    ServerMessage::Registered { device_id: DEVICE_ID.into() }
}

/// An agent registered with the scripted server, its `Ready` event consumed.
pub async fn registered_agent(listener: &TcpListener, url: &str) -> (Socket, mpsc::UnboundedReceiver<AgentEvent>) {
    let mut events = spawn_agent(url.to_owned());
    let (mut server, _) = accept_registration(listener).await;
    reply(&mut server, registered()).await;
    assert!(matches!(next_event(&mut events).await, AgentEvent::Ready { .. }));
    (server, events)
}

pub async fn next_event(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> AgentEvent {
    tokio::time::timeout(STEP, events.recv()).await.expect("no agent event").expect("agent stopped")
}

/// Plays a viewer that knows `password` up to its proof, through the scripted
/// server. Returns the viewer's session key; what the agent answers to the
/// proof (accept or reject) is the next message.
pub async fn prove(server: &mut Socket, session_id: &str, password: &str) -> SessionKey {
    let (viewer, hello) = ViewerAuth::start(password, DEVICE_ID);
    reply(server, ServerMessage::ConnectRequest { session_id: session_id.into(), hello }).await;
    let challenge = match next_message(server).await {
        Some(ClientMessage::Challenge { session_id: id, challenge }) => {
            assert_eq!(id, session_id);
            challenge
        }
        other => panic!("expected the agent's half of the key exchange, got {other:?}"),
    };
    let key = viewer.finish(&challenge).unwrap();
    let proof = key.proof(Party::Viewer, session_id);
    reply(server, ServerMessage::Proof { session_id: session_id.into(), proof }).await;
    key
}

/// Like [`prove`] with the right password, through to the agent accepting
/// (and proving itself back).
pub async fn authenticate(server: &mut Socket, session_id: &str) -> SessionKey {
    let key = prove(server, session_id, PASSWORD).await;
    match next_message(server).await {
        Some(ClientMessage::Accept { session_id: id, proof }) => {
            assert_eq!(id, session_id);
            assert!(key.verify_proof(Party::Agent, session_id, &proof), "the agent proves itself too");
        }
        other => panic!("expected the agent to accept, got {other:?}"),
    }
    key
}
