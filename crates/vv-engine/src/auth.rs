//! Proving the session password without it ever leaving either machine.
//!
//! Viewer and agent run SPAKE2, a password-authenticated key exchange,
//! through the signaling server. What the server (or anyone on the network)
//! sees is one message from each side and a few MACs:
//!
//! * None of it reveals the password, and none of it lets a guess be checked
//!   offline. All an attacker can do is try one password per attempt against
//!   the live agent, which counts the failures and locks out.
//! * Both ends come out with the same [`SessionKey`] only if they used the
//!   same password, and each proves that to the other ([`SessionKey::proof`]):
//!   the agent knows the viewer has the password, and the viewer knows it is
//!   talking to the real agent and not to something posing as it.
//!
//! The key then signs the SDP offer and answer ([`SessionKey::sign_sdp`]).
//! An SDP carries the fingerprint of its sender's DTLS certificate, and the
//! WebRTC stack refuses a peer whose certificate does not match it. So a
//! signed SDP means the encrypted channel ends at whoever knows the password:
//! a server, or anyone in the middle, that swaps the SDPs to sit between the
//! two is detected instead of trusted.
//!
//! SPAKE2 comes from the RustCrypto `spake2` crate, which has not had a
//! formal security audit.

use anyhow::{Context, Result, anyhow};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// Domain separation for everything derived here. Changing the scheme means
/// changing this, so that old and new can never be confused.
const CONTEXT: &[u8] = b"versaviewer session auth v1";
const VIEWER_IDENTITY: &[u8] = b"versaviewer viewer";

/// Which end a proof or a signature comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Party {
    Viewer,
    Agent,
}

impl Party {
    fn label(self) -> &'static [u8] {
        match self {
            Party::Viewer => b"viewer",
            Party::Agent => b"agent",
        }
    }
}

/// The viewer's half of the exchange, between its two messages.
pub struct ViewerAuth(Spake2<Ed25519Group>);

impl ViewerAuth {
    /// Starts the exchange for a session with `device_id`. Returns the
    /// message that goes out with the connection request.
    pub fn start(password: &str, device_id: &str) -> (Self, String) {
        let (state, message) = Spake2::<Ed25519Group>::start_a(
            &Password::new(password.as_bytes()),
            &Identity::new(VIEWER_IDENTITY),
            // The key is tied to the device asked for: an exchange cannot be
            // replayed against another device that has the same password.
            &Identity::new(device_id.as_bytes()),
        );
        (Self(state), hex::encode(message))
    }

    /// Completes the exchange with the agent's reply.
    pub fn finish(self, challenge: &str) -> Result<SessionKey> {
        let message = hex::decode(challenge).context("malformed key-exchange message")?;
        let key = self.0.finish(&message).map_err(|e| anyhow!("invalid key-exchange message: {e:?}"))?;
        SessionKey::new(key)
    }
}

/// The agent's half: answers the viewer's `hello` in one step. Returns the
/// key and the message to send back.
pub fn respond(password: &str, device_id: &str, hello: &str) -> Result<(SessionKey, String)> {
    let message = hex::decode(hello).context("malformed key-exchange message")?;
    let (state, challenge) = Spake2::<Ed25519Group>::start_b(
        &Password::new(password.as_bytes()),
        &Identity::new(VIEWER_IDENTITY),
        &Identity::new(device_id.as_bytes()),
    );
    let key = state.finish(&message).map_err(|e| anyhow!("invalid key-exchange message: {e:?}"))?;
    Ok((SessionKey::new(key)?, hex::encode(challenge)))
}

/// What both ends share after the exchange, if they used the same password.
#[derive(Clone)]
pub struct SessionKey([u8; 32]);

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKey(..)") // never in a log
    }
}

impl SessionKey {
    fn new(key: Vec<u8>) -> Result<Self> {
        let key: [u8; 32] = key.try_into().map_err(|_| anyhow!("unexpected session key length"))?;
        Ok(Self(key))
    }

    /// MAC over `parts`. Each part goes in with its length, so two different
    /// lists of parts can never produce the same input.
    fn mac(&self, parts: &[&[u8]]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        mac.update(CONTEXT);
        for part in parts {
            mac.update(&(part.len() as u64).to_le_bytes());
            mac.update(part);
        }
        mac
    }

    fn proof_mac(&self, by: Party, session_id: &str) -> Hmac<Sha256> {
        self.mac(&[b"proof", by.label(), session_id.as_bytes()])
    }

    fn sdp_mac(&self, by: Party, session_id: &str, sdp: &str) -> Hmac<Sha256> {
        self.mac(&[b"sdp", by.label(), session_id.as_bytes(), sdp.as_bytes()])
    }

    /// `by`'s proof that it holds this key, i.e. that it knows the password.
    pub fn proof(&self, by: Party, session_id: &str) -> String {
        hex::encode(self.proof_mac(by, session_id).finalize().into_bytes())
    }

    /// Checks the other side's proof, in constant time.
    pub fn verify_proof(&self, by: Party, session_id: &str, proof: &str) -> bool {
        hex::decode(proof).is_ok_and(|bytes| self.proof_mac(by, session_id).verify_slice(&bytes).is_ok())
    }

    /// Signs the SDP that `by` is about to send.
    pub fn sign_sdp(&self, by: Party, session_id: &str, sdp: &str) -> String {
        hex::encode(self.sdp_mac(by, session_id, sdp).finalize().into_bytes())
    }

    /// Checks that `sdp` is exactly what `by` signed, in constant time.
    pub fn verify_sdp(&self, by: Party, session_id: &str, sdp: &str, mac: &str) -> bool {
        hex::decode(mac).is_ok_and(|bytes| self.sdp_mac(by, session_id, sdp).verify_slice(&bytes).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "123456789";
    const SESSION: &str = "session-1";

    /// Runs the whole exchange; the two keys match only for equal passwords.
    fn exchange(viewer_password: &str, agent_password: &str) -> (SessionKey, SessionKey) {
        let (viewer, hello) = ViewerAuth::start(viewer_password, DEVICE);
        let (agent_key, challenge) = respond(agent_password, DEVICE, &hello).unwrap();
        (viewer.finish(&challenge).unwrap(), agent_key)
    }

    #[test]
    fn the_same_password_proves_each_side_to_the_other() {
        let (viewer, agent) = exchange("k7mq2xpa", "k7mq2xpa");
        assert!(agent.verify_proof(Party::Viewer, SESSION, &viewer.proof(Party::Viewer, SESSION)));
        assert!(viewer.verify_proof(Party::Agent, SESSION, &agent.proof(Party::Agent, SESSION)));
    }

    #[test]
    fn a_wrong_password_proves_nothing() {
        let (viewer, agent) = exchange("k7mq2xpb", "k7mq2xpa");
        assert!(!agent.verify_proof(Party::Viewer, SESSION, &viewer.proof(Party::Viewer, SESSION)));
        assert!(!viewer.verify_proof(Party::Agent, SESSION, &agent.proof(Party::Agent, SESSION)));
    }

    #[test]
    fn a_proof_is_only_good_for_its_own_side_and_session() {
        let (viewer, agent) = exchange("k7mq2xpa", "k7mq2xpa");
        let proof = viewer.proof(Party::Viewer, SESSION);
        assert!(!agent.verify_proof(Party::Agent, SESSION, &proof), "not reusable as the agent's");
        assert!(!agent.verify_proof(Party::Viewer, "session-2", &proof), "nor in another session");
        assert!(!agent.verify_proof(Party::Viewer, SESSION, "not hex"));
        assert!(!agent.verify_proof(Party::Viewer, SESSION, ""));
    }

    #[test]
    fn the_exchange_is_tied_to_the_device_asked_for() {
        let (viewer, hello) = ViewerAuth::start("k7mq2xpa", "111111111");
        let (agent_key, challenge) = respond("k7mq2xpa", "222222222", &hello).unwrap();
        let viewer_key = viewer.finish(&challenge).unwrap();
        assert!(!agent_key.verify_proof(Party::Viewer, SESSION, &viewer_key.proof(Party::Viewer, SESSION)));
    }

    #[test]
    fn a_signed_sdp_cannot_be_altered_or_passed_off_as_the_other_sides() {
        let (viewer, agent) = exchange("k7mq2xpa", "k7mq2xpa");
        let offer = r#"{"type":"offer","sdp":"a=fingerprint:sha-256 AA:BB"}"#;
        let mac = viewer.sign_sdp(Party::Viewer, SESSION, offer);
        assert!(agent.verify_sdp(Party::Viewer, SESSION, offer, &mac));

        let swapped = offer.replace("AA:BB", "CC:DD"); // what someone in the middle would do
        assert!(!agent.verify_sdp(Party::Viewer, SESSION, &swapped, &mac));
        assert!(!agent.verify_sdp(Party::Agent, SESSION, offer, &mac), "an offer is not an answer");
        assert!(!agent.verify_sdp(Party::Viewer, "session-2", offer, &mac));

        // Someone who does not know the password cannot sign at all.
        let (stranger, _) = exchange("otra-clave", "otra-clave");
        let forged = stranger.sign_sdp(Party::Viewer, SESSION, &swapped);
        assert!(!agent.verify_sdp(Party::Viewer, SESSION, &swapped, &forged));
    }

    #[test]
    fn every_exchange_gives_a_different_key() {
        let (first, _) = exchange("k7mq2xpa", "k7mq2xpa");
        let (second, _) = exchange("k7mq2xpa", "k7mq2xpa");
        assert_ne!(first.proof(Party::Viewer, SESSION), second.proof(Party::Viewer, SESSION));
    }

    #[test]
    fn what_travels_does_not_contain_the_password() {
        let password = "contraseña-muy-reconocible";
        let (viewer, hello) = ViewerAuth::start(password, DEVICE);
        let (agent_key, challenge) = respond(password, DEVICE, &hello).unwrap();
        let viewer_key = viewer.finish(&challenge).unwrap();
        let sent = [
            hello,
            challenge,
            viewer_key.proof(Party::Viewer, SESSION),
            agent_key.proof(Party::Agent, SESSION),
        ];
        for message in sent {
            assert!(!message.contains(password));
            assert!(!message.contains(&hex::encode(password)));
        }
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        assert!(respond("k7mq2xpa", DEVICE, "not hex").is_err());
        assert!(respond("k7mq2xpa", DEVICE, "00ff").is_err());
        let (viewer, _) = ViewerAuth::start("k7mq2xpa", DEVICE);
        assert!(viewer.finish("").is_err());
    }
}
