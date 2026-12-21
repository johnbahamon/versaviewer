//! End-to-end check of the Connection Engine on localhost: SDP exchange,
//! ICE (candidates in the SDP and trickled), DTLS connectivity, H.264 over
//! RTP and the control DataChannel.

use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use vv_codec::{EncoderSettings, H264Decoder, H264Encoder};
use vv_protocol::control::ControlMessage;
use vv_transport::{ConnectionState, Peer, PeerEvent, Role, TransportConfig};

type Events = UnboundedReceiver<PeerEvent>;

fn init_logs() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
}

/// The default: gathering finishes well within the wait, so offer and answer
/// carry every candidate and nothing has to be trickled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewer_receives_video_and_agent_receives_input() {
    init_logs();
    // Host candidates only: no STUN needed on loopback.
    let config = TransportConfig { ice_servers: vec![], ..Default::default() };
    let (mut viewer, mut viewer_events) = Peer::new(Role::Viewer, &config).await.unwrap();
    let (mut agent, mut agent_events) = Peer::new(Role::Agent, &config).await.unwrap();

    let offer = viewer.create_offer().await.unwrap();
    assert!(offer.contains("a=candidate:"), "the offer carries the gathered candidates");
    let answer = agent.answer_offer(&offer).await.unwrap();
    assert!(answer.contains("a=candidate:"), "the answer carries the gathered candidates");
    viewer.accept_answer(&answer).await.unwrap();

    connect(&mut viewer, &mut viewer_events, &mut agent, &mut agent_events).await;
    exchange_media(&viewer, &mut viewer_events, &agent, &mut agent_events).await;
    viewer.close().await;
    agent.close().await;
}

/// No wait at all: the SDP goes out before gathering, and the session only
/// connects if the candidates relayed afterwards are used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connects_with_trickled_candidates() {
    init_logs();
    let config =
        TransportConfig { ice_servers: vec![], relay_only: false, gather_wait: Duration::ZERO };
    let (mut viewer, mut viewer_events) = Peer::new(Role::Viewer, &config).await.unwrap();
    let (mut agent, mut agent_events) = Peer::new(Role::Agent, &config).await.unwrap();

    let offer = viewer.create_offer().await.unwrap();
    // One candidate reaches the agent *before* the offer. That must be
    // tolerated: it is kept until the offer is in.
    let early = tokio::time::timeout(Duration::from_secs(5), next_candidate(&mut viewer_events))
        .await
        .expect("viewer gathered no candidate");
    agent.add_remote_candidate(&early).await.unwrap();
    let answer = agent.answer_offer(&offer).await.unwrap();
    viewer.accept_answer(&answer).await.unwrap();

    connect(&mut viewer, &mut viewer_events, &mut agent, &mut agent_events).await;
    exchange_media(&viewer, &mut viewer_events, &agent, &mut agent_events).await;
    viewer.close().await;
    agent.close().await;
}

#[tokio::test]
async fn malformed_remote_candidate_is_an_error_not_a_panic() {
    let config = TransportConfig { ice_servers: vec![], ..Default::default() };
    let (mut agent, _events) = Peer::new(Role::Agent, &config).await.unwrap();
    assert!(agent.add_remote_candidate("not json").await.is_err());
    agent.close().await;
}

async fn next_candidate(events: &mut Events) -> String {
    loop {
        if let PeerEvent::LocalCandidate(c) = events.recv().await.expect("peer events closed") {
            return c;
        }
    }
}

/// Relays trickled candidates both ways, as the signaling server would, until
/// the agent is connected and its control channel is open.
async fn connect(
    viewer: &mut Peer,
    viewer_events: &mut Events,
    agent: &mut Peer,
    agent_events: &mut Events,
) {
    let connect = async {
        let (mut connected, mut open) = (false, false);
        while !(connected && open) {
            tokio::select! {
                evt = agent_events.recv() => match evt.expect("agent events closed") {
                    PeerEvent::LocalCandidate(c) => viewer.add_remote_candidate(&c).await.unwrap(),
                    PeerEvent::State(ConnectionState::Connected) => connected = true,
                    PeerEvent::ControlOpen => open = true,
                    PeerEvent::State(s @ (ConnectionState::Failed | ConnectionState::Closed)) => {
                        panic!("agent connection {s}")
                    }
                    _ => {}
                },
                evt = viewer_events.recv() => {
                    if let PeerEvent::LocalCandidate(c) = evt.expect("viewer events closed") {
                        agent.add_remote_candidate(&c).await.unwrap();
                    }
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), connect).await.expect("agent never connected");
}

/// The agent streams real H.264 that the viewer decodes; the viewer sends
/// one input event that the agent receives.
async fn exchange_media(
    viewer: &Peer,
    viewer_events: &mut Events,
    agent: &Peer,
    agent_events: &mut Events,
) {
    let (w, h) = (640u32, 360u32);
    let mut enc = H264Encoder::new(w, h, EncoderSettings::default()).unwrap();
    let streamer = async {
        for i in 0..60u32 {
            let rgba: Vec<u8> = (0..w * h)
                .flat_map(|p| [((p + i * 4) % 256) as u8, 64, 160, 255])
                .collect();
            if let Some(frame) = enc.encode_rgba(&rgba, w, h).unwrap() {
                agent.send_video_frame(frame.data, Duration::from_millis(33)).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    };

    let key = || ControlMessage::Key { code: "KeyA".into(), down: true };
    let receiver = async {
        let mut dec = H264Decoder::new().unwrap();
        let mut decoded = 0;
        let mut sent_input = false;
        while decoded < 10 {
            match viewer_events.recv().await.expect("viewer events closed") {
                PeerEvent::VideoFrame(au) => {
                    if let Some(f) = dec.decode(&au).unwrap() {
                        assert_eq!((f.width, f.height), (w, h));
                        decoded += 1;
                    }
                }
                PeerEvent::ControlOpen if !sent_input => {
                    viewer.send_control(&key()).await.unwrap();
                    sent_input = true;
                }
                _ => {}
            }
        }
        if !sent_input {
            viewer.send_control(&key()).await.unwrap();
        }
        decoded
    };

    let (_, decoded) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(streamer, receiver)
    })
    .await
    .expect("video did not arrive in time");
    assert!(decoded >= 10);

    let got_key = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(PeerEvent::Control(msg)) = agent_events.recv().await {
                return msg;
            }
        }
    })
    .await
    .expect("agent never got the input event");
    assert_eq!(got_key, key());
}
