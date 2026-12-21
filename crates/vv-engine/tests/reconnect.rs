//! The agent keeps itself registered with the signaling server: it waits for
//! a server that is not up yet and comes back, under the same identity, when
//! the connection drops or the registration is refused. And it leaves in an
//! orderly way when it is closed on purpose.

mod common;

use common::*;
use std::sync::Arc;
use tokio::net::TcpListener;
use vv_engine::agent::{AgentEvent, run_agent, run_agent_until};
use vv_protocol::signal::{ClientMessage, ServerMessage};

#[tokio::test]
async fn reconnects_with_the_same_identity_after_losing_the_server() {
    let (listener, url) = listen().await;
    let mut events = spawn_agent(url);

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

#[tokio::test]
async fn closing_the_agent_ends_what_it_had_started_and_disconnects() {
    let (listener, url) = listen().await;
    let (close, closed) = tokio::sync::oneshot::channel::<()>();
    let agent = tokio::spawn(run_agent_until(config(url), Arc::new(NeverAsked), |_| {}, async {
        let _ = closed.await;
    }));

    let (mut server, _) = accept_registration(&listener).await;
    reply(&mut server, registered()).await;
    // A viewer with the right password: unattended, so accepted at once.
    authenticate(&mut server, "s1").await;

    // Closed before the viewer's offer arrives: the session is called off...
    close.send(()).unwrap();
    assert_eq!(
        next_message(&mut server).await,
        Some(ClientMessage::Hangup { session_id: "s1".into() })
    );
    // ...the agent leaves the server, and its run ends without an error.
    assert_eq!(next_message(&mut server).await, None);
    let result = tokio::time::timeout(STEP, agent).await.expect("the agent kept running");
    assert!(result.unwrap().is_ok());
}
