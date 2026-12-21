//! Signaling messages (agent/viewer <-> signaling server).
//!
//! Flow (protocol version 3):
//!
//! ```text
//! agent  -> server : Register { device_id }
//! viewer -> server : Connect { device_id, hello }
//! server -> agent  : ConnectRequest { session_id, hello }
//! agent  -> server : Challenge { session_id, challenge }   (relayed to viewer)
//! viewer -> server : Proof { session_id, proof }           (relayed to agent)
//! agent            : checks the proof, then asks the local user for consent
//! agent  -> server : Accept { session_id, proof } | Reject { session_id, reason }
//! server -> viewer : Accepted { session_id, proof } | Rejected { .. }
//! viewer -> server : Sdp { session_id, sdp, mac }          (offer, relayed to agent)
//! agent  -> server : Sdp { session_id, sdp, mac }          (answer, relayed to viewer)
//! any    -> server : Candidate { session_id, candidate }   (relayed as gathered)
//! any    -> server : Hangup { session_id }
//! ```
//!
//! The password never appears. `hello` and `challenge` are the two messages
//! of a password-authenticated key exchange; `proof` shows each side that
//! the other came out with the same key, i.e. knows the password; `mac`
//! signs each SDP with that key. The server relays all of it and can read
//! none of it (see `vv_engine::auth`). The agent only answers a `Proof`:
//! a viewer that has not proved the password gets no SDP from it, so learns
//! nothing about the agent's network.
//!
//! Offer and answer are sent as soon as they exist, without waiting for all
//! of ICE gathering; each side then trickles the remaining candidates. A
//! sender always emits its `Sdp` before its first `Candidate`, and the server
//! preserves order.

use serde::{Deserialize, Serialize};

/// `reason` values of [`ServerMessage::Rejected`] that a viewer acts on.
/// Every other reason is only shown to the user.
pub mod rejection {
    /// No agent is registered under that ID right now (set by the server).
    pub const DEVICE_OFFLINE: &str = "device offline";
    /// The agent is in another session (set by the agent).
    pub const BUSY: &str = "busy";
}

/// Messages sent by agents and viewers to the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Agent announces itself as reachable under `device_id`.
    Register { device_id: String, protocol: u32 },
    /// Viewer asks to open a session with `device_id`. `hello` opens the
    /// password-authenticated key exchange.
    Connect { device_id: String, hello: String, protocol: u32 },
    /// Agent's half of the key exchange.
    Challenge { session_id: String, challenge: String },
    /// Viewer's proof that it knows the password.
    Proof { session_id: String, proof: String },
    /// Agent accepts a pending session, with its own proof.
    Accept { session_id: String, proof: String },
    /// Agent rejects a pending session.
    Reject { session_id: String, reason: String },
    /// SDP offer/answer, signed with the session key (`mac`), relayed to the
    /// other side of the session.
    Sdp { session_id: String, sdp: String, mac: String },
    /// One local ICE candidate (JSON `RTCIceCandidateInit`), relayed to the
    /// other side of the session.
    Candidate { session_id: String, candidate: String },
    /// Either side ends the session.
    Hangup { session_id: String },
}

/// Messages sent by the server to agents and viewers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Agent registration confirmed.
    Registered { device_id: String },
    /// A viewer wants to connect to this agent.
    ConnectRequest { session_id: String, hello: String },
    /// Viewer: the agent's half of the key exchange.
    Challenge { session_id: String, challenge: String },
    /// Agent: the viewer's proof that it knows the password.
    Proof { session_id: String, proof: String },
    /// Viewer: the agent accepted (and proved itself), proceed with the SDP offer.
    Accepted { session_id: String, proof: String },
    /// Viewer: the agent (or server) rejected the session.
    Rejected { session_id: Option<String>, reason: String },
    /// SDP relayed from the other peer.
    Sdp { session_id: String, sdp: String, mac: String },
    /// ICE candidate relayed from the other peer.
    Candidate { session_id: String, candidate: String },
    /// The other side ended the session (or disconnected).
    Hangup { session_id: String },
    /// Protocol / server-side error.
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_message_uses_snake_case_tag() {
        let msg = ClientMessage::Connect {
            device_id: "123456789".into(),
            hello: "41ab".into(),
            protocol: 3,
        };
        let json = crate::encode(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"connect","device_id":"123456789","hello":"41ab","protocol":3}"#
        );
        assert_eq!(crate::decode::<ClientMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn server_message_roundtrip() {
        let msg = ServerMessage::Rejected { session_id: None, reason: "offline".into() };
        let json = crate::encode(&msg).unwrap();
        assert_eq!(crate::decode::<ServerMessage>(&json).unwrap(), msg);
    }

    #[test]
    fn candidate_has_the_same_shape_in_both_directions() {
        let json = r#"{"type":"candidate","session_id":"s1","candidate":"{}"}"#;
        let client = ClientMessage::Candidate { session_id: "s1".into(), candidate: "{}".into() };
        assert_eq!(crate::encode(&client).unwrap(), json);
        assert_eq!(
            crate::decode::<ServerMessage>(json).unwrap(),
            ServerMessage::Candidate { session_id: "s1".into(), candidate: "{}".into() }
        );
    }
}
