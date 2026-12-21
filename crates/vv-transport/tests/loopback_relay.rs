//! The in-process relay speaks the signaling protocol well enough for one
//! agent and one viewer to set a session up through it.

use std::time::Duration;
use vv_protocol::PROTOCOL_VERSION;
use vv_protocol::signal::{ClientMessage, ServerMessage, rejection};
use vv_transport::{LoopbackRelay, SignalingClient};

async fn next(client: &mut SignalingClient) -> ServerMessage {
    tokio::time::timeout(Duration::from_secs(5), client.recv())
        .await
        .expect("no message from the relay")
        .expect("relay closed the connection")
}

fn connect(device_id: &str) -> ClientMessage {
    ClientMessage::Connect { device_id: device_id.into(), hello: "aa".into(), protocol: PROTOCOL_VERSION }
}

#[tokio::test]
async fn relays_a_session_between_agent_and_viewer() {
    let relay = LoopbackRelay::start().await.unwrap();

    let mut agent = SignalingClient::connect(&relay.url).await.unwrap();
    agent
        .send(ClientMessage::Register { device_id: "123456789".into(), protocol: PROTOCOL_VERSION })
        .unwrap();
    assert_eq!(next(&mut agent).await, ServerMessage::Registered { device_id: "123456789".into() });

    let mut viewer = SignalingClient::connect(&relay.url).await.unwrap();
    viewer.send(connect("123456789")).unwrap();
    let ServerMessage::ConnectRequest { session_id, hello } = next(&mut agent).await else {
        panic!("expected a connect request");
    };
    assert_eq!(hello, "aa");
    let id = || session_id.clone();

    // The key exchange and the proofs are relayed untouched, like the SDP.
    agent.send(ClientMessage::Challenge { session_id: id(), challenge: "bb".into() }).unwrap();
    assert_eq!(next(&mut viewer).await, ServerMessage::Challenge { session_id: id(), challenge: "bb".into() });
    viewer.send(ClientMessage::Proof { session_id: id(), proof: "cc".into() }).unwrap();
    assert_eq!(next(&mut agent).await, ServerMessage::Proof { session_id: id(), proof: "cc".into() });
    agent.send(ClientMessage::Accept { session_id: id(), proof: "dd".into() }).unwrap();
    assert_eq!(next(&mut viewer).await, ServerMessage::Accepted { session_id: id(), proof: "dd".into() });

    let sdp = |sdp: &str| ClientMessage::Sdp { session_id: id(), sdp: sdp.into(), mac: "ee".into() };
    let relayed = |sdp: &str| ServerMessage::Sdp { session_id: id(), sdp: sdp.into(), mac: "ee".into() };
    viewer.send(sdp("offer")).unwrap();
    assert_eq!(next(&mut agent).await, relayed("offer"));
    agent.send(sdp("answer")).unwrap();
    assert_eq!(next(&mut viewer).await, relayed("answer"));
    agent.send(ClientMessage::Candidate { session_id: id(), candidate: "c".into() }).unwrap();
    assert_eq!(
        next(&mut viewer).await,
        ServerMessage::Candidate { session_id: id(), candidate: "c".into() }
    );

    // The viewer goes away without a word: the agent still learns the session is over.
    drop(viewer);
    assert_eq!(next(&mut agent).await, ServerMessage::Hangup { session_id: id() });
}

#[tokio::test]
async fn an_unknown_device_is_offline() {
    let relay = LoopbackRelay::start().await.unwrap();
    let mut viewer = SignalingClient::connect(&relay.url).await.unwrap();
    viewer.send(connect("999999999")).unwrap();
    assert_eq!(
        next(&mut viewer).await,
        ServerMessage::Rejected { session_id: None, reason: rejection::DEVICE_OFFLINE.into() }
    );
}
