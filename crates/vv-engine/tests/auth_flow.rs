//! The password proof, seen from where an attacker would stand: the
//! signaling server. Each test plays that server, and through it a viewer or
//! an agent that is not what it claims to be.

mod common;

use common::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vv_engine::TransportConfig;
use vv_engine::agent::AgentEvent;
use vv_engine::auth::{self, Party};
use vv_engine::viewer::{ViewerConfig, ViewerEvent, ViewerHandle, start_viewer};
use vv_protocol::signal::{ClientMessage, ServerMessage};

fn connect_request(session_id: &str, hello: String) -> ServerMessage {
    ServerMessage::ConnectRequest { session_id: session_id.into(), hello }
}

fn rejection_of(msg: Option<ClientMessage>) -> String {
    match msg {
        Some(ClientMessage::Reject { reason, .. }) => reason,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

// ------------------------------------------------------------ the agent

#[tokio::test]
async fn nothing_the_agent_sends_contains_the_password() {
    let (listener, url) = listen().await;
    let (mut server, _events) = registered_agent(&listener, &url).await;

    let (viewer, hello) = auth::ViewerAuth::start(PASSWORD, DEVICE_ID);
    reply(&mut server, connect_request("s1", hello)).await;
    let mut seen = Vec::new();
    let challenge = next_text(&mut server).await.unwrap();
    seen.push(challenge.clone());
    let Ok(ClientMessage::Challenge { challenge, .. }) = vv_protocol::decode(&challenge) else {
        panic!("expected the agent's half of the key exchange");
    };
    let key = viewer.finish(&challenge).unwrap();
    let proof = key.proof(Party::Viewer, "s1");
    reply(&mut server, ServerMessage::Proof { session_id: "s1".into(), proof }).await;
    seen.push(next_text(&mut server).await.unwrap());

    for frame in &seen {
        assert!(!frame.contains(PASSWORD), "{frame}");
    }
    assert!(seen[1].contains("\"accept\""), "{}", seen[1]);
}

#[tokio::test]
async fn a_wrong_password_is_rejected_and_five_of_them_lock_the_agent() {
    let (listener, url) = listen().await;
    let (mut server, mut events) = registered_agent(&listener, &url).await;

    for attempt in 0..5 {
        let session_id = format!("wrong-{attempt}");
        prove(&mut server, &session_id, "not-the-password").await;
        assert_eq!(rejection_of(next_message(&mut server).await), "invalid credentials");
        assert!(matches!(next_event(&mut events).await, AgentEvent::Rejected { .. }));
    }

    // Locked: the agent does not even start a key exchange now, so each
    // further try costs a guesser the full wait, not a round trip.
    let (_, hello) = auth::ViewerAuth::start(PASSWORD, DEVICE_ID);
    reply(&mut server, connect_request("locked", hello)).await;
    let reason = rejection_of(next_message(&mut server).await);
    assert!(reason.starts_with("too many failed attempts"), "{reason}");
}

#[tokio::test]
async fn an_offer_that_is_not_signed_with_the_session_key_is_refused() {
    let (listener, url) = listen().await;
    let (mut server, _events) = registered_agent(&listener, &url).await;

    // The viewer is genuine, but the server swaps its offer for its own:
    // exactly what sitting in the middle of the session takes.
    let key = authenticate(&mut server, "s1").await;
    let genuine = r#"{"type":"offer","sdp":"v=0 a=fingerprint:sha-256 AA"}"#;
    let swapped = r#"{"type":"offer","sdp":"v=0 a=fingerprint:sha-256 EE"}"#;
    let mac = key.sign_sdp(Party::Viewer, "s1", genuine);
    reply(&mut server, ServerMessage::Sdp { session_id: "s1".into(), sdp: swapped.into(), mac }).await;
    assert_eq!(
        next_message(&mut server).await,
        Some(ClientMessage::Hangup { session_id: "s1".into() }),
        "no answer, so nothing about the agent's network either"
    );

    // And the agent is free for a genuine session again.
    authenticate(&mut server, "s2").await;
}

#[tokio::test]
async fn a_viewer_that_never_proves_the_password_does_not_keep_the_agent_busy() {
    let (listener, url) = listen().await;
    let (mut server, _events) = registered_agent(&listener, &url).await;

    let (_, hello) = auth::ViewerAuth::start("whatever", DEVICE_ID);
    reply(&mut server, connect_request("silent", hello)).await;
    assert!(matches!(next_message(&mut server).await, Some(ClientMessage::Challenge { .. })));

    // While that one is pending, anyone else is told the agent is busy...
    let (_, hello) = auth::ViewerAuth::start(PASSWORD, DEVICE_ID);
    reply(&mut server, connect_request("second", hello)).await;
    assert_eq!(rejection_of(next_message(&mut server).await), "busy");

    // ...but only until the silent viewer's time is up (10 s).
    let freed = next_message_within(&mut server, Duration::from_secs(20)).await;
    assert_eq!(rejection_of(freed), "timeout");
    authenticate(&mut server, "third").await;
}

// ----------------------------------------------------------- the viewer

/// A viewer under test, as the scripted server sees it.
struct Viewer {
    /// The server's end of its connection.
    server: Socket,
    /// The key-exchange message of its connection request...
    hello: String,
    /// ...and that request exactly as it travelled.
    request: String,
    /// The reason it ended with, once it has.
    ended: Arc<Mutex<Option<String>>>,
    /// Dropping the handle is how a UI ends the session: kept for the test's duration.
    _handle: ViewerHandle,
}

/// Starts a viewer against the scripted server, up to its connection request.
async fn viewer_connecting(listener: &tokio::net::TcpListener, url: &str) -> Viewer {
    let ended = Arc::new(Mutex::new(None));
    let handle = start_viewer(
        &tokio::runtime::Handle::current(),
        ViewerConfig {
            signaling_url: url.to_owned(),
            device_id: DEVICE_ID.into(),
            password: PASSWORD.into(),
            transport: TransportConfig { ice_servers: vec![], ..Default::default() },
            clipboard: None,
            reconnect_window: None,
        },
        {
            let ended = ended.clone();
            move |event| {
                if let ViewerEvent::Ended(reason) = event {
                    *ended.lock().unwrap() = Some(reason);
                }
            }
        },
    );
    let mut server = accept(listener).await;
    let request = next_text(&mut server).await.expect("the viewer hung up");
    let Ok(ClientMessage::Connect { device_id, hello, .. }) = vv_protocol::decode(&request) else {
        panic!("expected a connection request, got {request}");
    };
    assert_eq!(device_id, DEVICE_ID);
    Viewer { server, hello, request, ended, _handle: handle }
}

async fn reason_it_ended(ended: &Arc<Mutex<Option<String>>>) -> String {
    let wait = async {
        loop {
            if let Some(reason) = ended.lock().unwrap().clone() {
                return reason;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(STEP, wait).await.expect("the viewer did not end")
}

#[tokio::test]
async fn the_viewer_does_not_trust_an_agent_that_cannot_prove_the_password() {
    let (listener, url) = listen().await;
    let Viewer { mut server, hello, request, ended, _handle } = viewer_connecting(&listener, &url).await;
    assert!(!request.contains(PASSWORD), "the request does not carry the password: {request}");

    // An impostor (the server itself, say) answers in the agent's place. It
    // can run the exchange, but with a password of its own.
    let (impostor_key, challenge) = auth::respond("a-guess", DEVICE_ID, &hello).unwrap();
    reply(&mut server, ServerMessage::Challenge { session_id: "s1".into(), challenge }).await;
    let proof = next_text(&mut server).await.unwrap();
    assert!(!proof.contains(PASSWORD), "nor does the proof: {proof}");
    let accepted = ServerMessage::Accepted {
        session_id: "s1".into(),
        proof: impostor_key.proof(Party::Agent, "s1"),
    };
    reply(&mut server, accepted).await;

    let reason = reason_it_ended(&ended).await;
    assert!(reason.contains("no demostró conocer la contraseña"), "{reason}");
    // It left without sending an offer: the impostor learns nothing about it.
    assert_eq!(next_message(&mut server).await, None);
}

#[tokio::test]
async fn the_viewer_refuses_an_answer_that_was_swapped_on_the_way() {
    let (listener, url) = listen().await;
    let Viewer { mut server, hello, ended, _handle, .. } = viewer_connecting(&listener, &url).await;

    // The agent is genuine this time...
    let (key, challenge) = auth::respond(PASSWORD, DEVICE_ID, &hello).unwrap();
    reply(&mut server, ServerMessage::Challenge { session_id: "s1".into(), challenge }).await;
    let Some(ClientMessage::Proof { proof, .. }) = next_message(&mut server).await else {
        panic!("expected the viewer's proof");
    };
    assert!(key.verify_proof(Party::Viewer, "s1", &proof));
    let accepted = ServerMessage::Accepted { session_id: "s1".into(), proof: key.proof(Party::Agent, "s1") };
    reply(&mut server, accepted).await;

    // ...and the viewer's offer arrives signed.
    let (sdp, mac) = loop {
        match next_message(&mut server).await {
            Some(ClientMessage::Sdp { sdp, mac, .. }) => break (sdp, mac),
            Some(ClientMessage::Candidate { .. }) => {}
            other => panic!("expected the viewer's offer, got {other:?}"),
        }
    };
    assert!(key.verify_sdp(Party::Viewer, "s1", &sdp, &mac));

    // But the server replaces the agent's answer with one of its own, signed
    // as well as it can without the key.
    let swapped = r#"{"type":"answer","sdp":"v=0 a=fingerprint:sha-256 EE"}"#;
    let forged = ServerMessage::Sdp { session_id: "s1".into(), sdp: swapped.into(), mac: "00".repeat(32) };
    reply(&mut server, forged).await;

    let reason = reason_it_ended(&ended).await;
    assert!(reason.contains("no está firmada con la clave de sesión"), "{reason}");
}
