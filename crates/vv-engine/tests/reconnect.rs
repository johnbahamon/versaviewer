//! The agent keeps itself registered with the signaling server: it waits for
//! a server that is not up yet and comes back, under the same identity, when
//! the connection drops or the registration is refused.
//!
//! The "server" here is a bare WebSocket listener scripted by each test.

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use vv_engine::agent::{
    AgentConfig, AgentEvent, ConsentPolicy, ConsentPrompt, ConsentRequest, VideoOptions, run_agent,
    run_agent_until,
};
use vv_engine::{EncoderSettings, TransportConfig};
use vv_protocol::signal::{ClientMessage, ServerMessage};

const DEVICE_ID: &str = "123456789";
const STEP: Duration = Duration::from_secs(10);

struct NeverAsked;

impl ConsentPrompt for NeverAsked {
    fn ask(&self, _request: &ConsentRequest) -> bool {
        false
    }
}

fn config(url: String) -> AgentConfig {
    AgentConfig {
        signaling_url: url,
        device_id: Some(DEVICE_ID.into()),
        transport: TransportConfig { ice_servers: vec![], ..Default::default() },
        encoder: EncoderSettings::default(),
        display: None,
        consent: ConsentPolicy::Unattended { password: "a-long-password".into() },
        video: VideoOptions::default(),
        clipboard: None,
    }
}

fn spawn_agent(url: String) -> mpsc::UnboundedReceiver<AgentEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run_agent(config(url), Arc::new(NeverAsked), move |e| {
        let _ = tx.send(e);
    }));
    rx
}

type Socket = WebSocketStream<TcpStream>;

/// Accepts the agent's next connection and returns the device ID it registers.
async fn accept_registration(listener: &TcpListener) -> (Socket, String) {
    let step = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        loop {
            if let Message::Text(text) = ws.next().await.expect("agent hung up").unwrap() {
                match vv_protocol::decode::<ClientMessage>(&text).unwrap() {
                    ClientMessage::Register { device_id, protocol } => {
                        assert_eq!(protocol, vv_protocol::PROTOCOL_VERSION);
                        return (ws, device_id);
                    }
                    other => panic!("expected a registration, got {other:?}"),
                }
            }
        }
    };
    tokio::time::timeout(STEP, step).await.expect("the agent did not connect")
}

async fn reply(ws: &mut Socket, msg: ServerMessage) {
    ws.send(Message::text(vv_protocol::encode(&msg).unwrap())).await.unwrap();
}

fn registered() -> ServerMessage {
    ServerMessage::Registered { device_id: DEVICE_ID.into() }
}

async fn next_event(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> AgentEvent {
    tokio::time::timeout(STEP, events.recv()).await.expect("no agent event").expect("agent stopped")
}

#[tokio::test]
async fn reconnects_with_the_same_identity_after_losing_the_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut events = spawn_agent(format!("ws://{}", listener.local_addr().unwrap()));

    let (mut first, id) = accept_registration(&listener).await;
    assert_eq!(id, DEVICE_ID);
    reply(&mut first, registered()).await;
    let AgentEvent::Ready { password, .. } = next_event(&mut events).await else {
        panic!("expected Ready");
    };

    drop(first); // the server goes away
    assert!(matches!(next_event(&mut events).await, AgentEvent::Offline { .. }));

    // A refused registration (e.g. the server still holds the old connection
    // under this ID) is retried too, instead of leaving the agent connected
    // but unreachable.
    let (mut refused, id) = accept_registration(&listener).await;
    assert_eq!(id, DEVICE_ID);
    reply(&mut refused, ServerMessage::Error { message: "device_id already online".into() }).await;
    let AgentEvent::Offline { reason, .. } = next_event(&mut events).await else {
        panic!("expected Offline");
    };
    assert!(reason.contains("device_id already online"), "{reason}");

    let (mut second, id) = accept_registration(&listener).await;
    assert_eq!(id, DEVICE_ID);
    reply(&mut second, registered()).await;
    let AgentEvent::Ready { password: again, .. } = next_event(&mut events).await else {
        panic!("expected Ready");
    };
    assert_eq!(again, password, "the credentials survive a reconnection");
}

#[tokio::test]
async fn waits_for_a_server_that_is_not_up_yet() {
    // Reserve a port, then free it: nothing listens when the agent starts.
    let addr = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let mut events = spawn_agent(format!("ws://{addr}"));
    assert!(matches!(next_event(&mut events).await, AgentEvent::Offline { .. }));

    let listener = TcpListener::bind(addr).await.unwrap();
    let (mut ws, _) = accept_registration(&listener).await;
    reply(&mut ws, registered()).await;
    loop {
        match next_event(&mut events).await {
            AgentEvent::Ready { .. } => break,
            AgentEvent::Offline { .. } => {} // attempts made before the server was up
            other => panic!("unexpected event {other:?}"),
        }
    }
}

#[tokio::test]
async fn an_unusable_url_is_an_error_instead_of_an_endless_retry() {
    let run = run_agent(config("http://127.0.0.1:1".into()), Arc::new(NeverAsked), |_| {});
    let result = tokio::time::timeout(STEP, run).await.expect("the agent kept retrying");
    assert!(result.is_err());
}

/// Next message the agent sends, as the scripted server sees it. `None` once
/// the agent has closed the connection.
async fn next_from_agent(ws: &mut Socket) -> Option<ClientMessage> {
    let step = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    return Some(vv_protocol::decode::<ClientMessage>(&text).unwrap());
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(_)) => {} // keep-alive pings
            }
        }
    };
    tokio::time::timeout(STEP, step).await.expect("nothing from the agent")
}

#[tokio::test]
async fn closing_the_agent_ends_what_it_had_started_and_disconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (close, closed) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(run_agent_until(config(url), Arc::new(NeverAsked), |_| {}, async {
        let _ = closed.await;
    }));

    let (mut server, _) = accept_registration(&listener).await;
    reply(&mut server, registered()).await;
    // A viewer with the right password: unattended, so accepted at once.
    reply(
        &mut server,
        ServerMessage::ConnectRequest { session_id: "s1".into(), password: "a-long-password".into() },
    )
    .await;
    assert_eq!(
        next_from_agent(&mut server).await,
        Some(ClientMessage::Accept { session_id: "s1".into() })
    );

    // Closed before the viewer's offer arrives: the session is called off...
    close.send(()).unwrap();
    assert_eq!(
        next_from_agent(&mut server).await,
        Some(ClientMessage::Hangup { session_id: "s1".into() })
    );
    // ...the agent leaves the server, and its run ends without an error.
    assert_eq!(next_from_agent(&mut server).await, None);
    let result = tokio::time::timeout(STEP, agent).await.expect("the agent kept running");
    assert!(result.unwrap().is_ok());
}
