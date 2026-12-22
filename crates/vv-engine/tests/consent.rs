//! The consent question, when the viewer stops waiting for its answer: it
//! has to leave the screen, and an answer given anyway must accept nothing.
//! Each test plays the signaling server, and through it the viewer.

mod common;

use common::*;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use vv_engine::agent::{AgentConfig, AgentEvent, ConsentPolicy, ConsentPrompt, ConsentRequest, run_agent};
use vv_engine::auth::Party;
use vv_protocol::signal::{ClientMessage, ServerMessage};

#[derive(Debug, PartialEq)]
enum Outcome {
    Answered(bool),
    Withdrawn,
}

/// A local user who takes their time: the question stays on screen until
/// the test answers it or, if the prompt heeds that, until it is withdrawn.
struct SlowUser {
    heeds_withdrawal: bool,
    asked: mpsc::UnboundedSender<ConsentRequest>,
    answers: Mutex<std::sync::mpsc::Receiver<bool>>,
    outcomes: mpsc::UnboundedSender<Outcome>,
}

impl ConsentPrompt for SlowUser {
    fn ask(&self, request: &ConsentRequest) -> bool {
        let _ = self.asked.send(request.clone());
        let answers = self.answers.lock().unwrap();
        loop {
            match answers.recv_timeout(Duration::from_millis(20)) {
                Ok(answer) => {
                    let _ = self.outcomes.send(Outcome::Answered(answer));
                    return answer;
                }
                Err(RecvTimeoutError::Timeout) if !(self.heeds_withdrawal && request.is_withdrawn()) => {}
                Err(_) => {
                    let _ = self.outcomes.send(Outcome::Withdrawn);
                    return false;
                }
            }
        }
    }
}

/// The test's side of a [`SlowUser`].
struct Screen {
    asked: mpsc::UnboundedReceiver<ConsentRequest>,
    answer: std::sync::mpsc::Sender<bool>,
    outcomes: mpsc::UnboundedReceiver<Outcome>,
}

impl Screen {
    /// The question that has just come up.
    async fn question(&mut self) -> ConsentRequest {
        tokio::time::timeout(STEP, self.asked.recv()).await.expect("nobody was asked").unwrap()
    }

    async fn outcome(&mut self) -> Outcome {
        tokio::time::timeout(STEP, self.outcomes.recv()).await.expect("the question is still up").unwrap()
    }
}

/// An agent that asks its user about every session, registered with the
/// scripted server. Returns its one-time password too.
async fn asking_agent(
    listener: &tokio::net::TcpListener,
    url: &str,
    heeds_withdrawal: bool,
) -> (Socket, String, Screen) {
    let (asked_tx, asked) = mpsc::unbounded_channel();
    let (answer, answers) = std::sync::mpsc::channel();
    let (outcomes_tx, outcomes) = mpsc::unbounded_channel();
    let user = SlowUser { heeds_withdrawal, asked: asked_tx, answers: Mutex::new(answers), outcomes: outcomes_tx };
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let config = AgentConfig { consent: ConsentPolicy::Prompt, ..config(url.to_owned()) };
    tokio::spawn(run_agent(config, Arc::new(user), move |e| {
        let _ = events_tx.send(e);
    }));
    let (mut server, _) = accept_registration(listener).await;
    reply(&mut server, registered()).await;
    let AgentEvent::Ready { password, .. } = next_event(&mut events).await else {
        panic!("expected the agent to be ready");
    };
    (server, password, Screen { asked, answer, outcomes })
}

fn hangup(session_id: &str) -> ServerMessage {
    ServerMessage::Hangup { session_id: session_id.into() }
}

#[tokio::test]
async fn a_question_the_viewer_stopped_waiting_for_is_withdrawn() {
    let (listener, url) = listen().await;
    let (mut server, password, mut screen) = asking_agent(&listener, &url, true).await;

    prove(&mut server, "s1", &password).await;
    let first = screen.question().await;
    assert_eq!(first.session_id, "s1");
    assert!(!first.is_withdrawn(), "the viewer is still waiting");

    reply(&mut server, hangup("s1")).await;
    assert_eq!(screen.outcome().await, Outcome::Withdrawn);
    assert!(first.is_withdrawn());

    // The agent is free again, and the next question is a new one.
    let key = prove(&mut server, "s2", &password).await;
    let second = screen.question().await;
    assert_eq!(second.session_id, "s2");
    assert!(!second.is_withdrawn());
    screen.answer.send(true).unwrap();
    match next_message(&mut server).await {
        Some(ClientMessage::Accept { session_id, proof }) => {
            assert_eq!(session_id, "s2");
            assert!(key.verify_proof(Party::Agent, "s2", &proof));
        }
        other => panic!("expected the agent to accept, got {other:?}"),
    }
    assert_eq!(screen.outcome().await, Outcome::Answered(true));
    assert!(!second.is_withdrawn(), "it was answered, not withdrawn");
}

#[tokio::test]
async fn losing_the_server_withdraws_the_question() {
    let (listener, url) = listen().await;
    let (mut server, password, mut screen) = asking_agent(&listener, &url, true).await;

    prove(&mut server, "s1", &password).await;
    let question = screen.question().await;
    drop(server);
    assert_eq!(screen.outcome().await, Outcome::Withdrawn);
    assert!(question.is_withdrawn());
}

/// A prompt that cannot take its question back (or a user faster than it):
/// the answer arrives after the viewer left, and must not let anybody in.
#[tokio::test]
async fn a_late_yes_to_a_withdrawn_question_accepts_nothing() {
    let (listener, url) = listen().await;
    let (mut server, password, mut screen) = asking_agent(&listener, &url, false).await;

    prove(&mut server, "s1", &password).await;
    screen.question().await;
    reply(&mut server, hangup("s1")).await;
    // Whoever asks next is somebody else, as far as the agent can tell.
    prove(&mut server, "s2", &password).await;

    // The yes meant for the first request, given with the second on its way.
    screen.answer.send(true).unwrap();
    assert_eq!(screen.outcome().await, Outcome::Answered(true));

    // The second question comes up once the first is off the screen, and
    // until it is answered the agent has accepted nobody.
    let second = screen.question().await;
    assert_eq!(second.session_id, "s2");
    let quiet = tokio::time::timeout(Duration::from_millis(500), next_message(&mut server)).await;
    assert!(quiet.is_err(), "the agent answered a request nobody consented to: {quiet:?}");

    screen.answer.send(false).unwrap();
    match next_message(&mut server).await {
        Some(ClientMessage::Reject { session_id, .. }) => assert_eq!(session_id, "s2"),
        other => panic!("expected the second request to be rejected, got {other:?}"),
    }
}
