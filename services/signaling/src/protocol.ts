// Mirror of crates/vv-protocol/src/signal.rs. Keep both in sync; the Rust
// tests pin the JSON shape (snake_case `type` tag).

export const PROTOCOL_VERSION = 3;

export type ClientMessage =
  | { type: "register"; device_id: string; protocol: number }
  | { type: "connect"; device_id: string; hello: string; protocol: number }
  | { type: "challenge"; session_id: string; challenge: string }
  | { type: "proof"; session_id: string; proof: string }
  | { type: "accept"; session_id: string; proof: string }
  | { type: "reject"; session_id: string; reason: string }
  | { type: "sdp"; session_id: string; sdp: string; mac: string }
  | { type: "candidate"; session_id: string; candidate: string }
  | { type: "hangup"; session_id: string };

export type ServerMessage =
  | { type: "registered"; device_id: string }
  | { type: "connect_request"; session_id: string; hello: string }
  | { type: "challenge"; session_id: string; challenge: string }
  | { type: "proof"; session_id: string; proof: string }
  | { type: "accepted"; session_id: string; proof: string }
  | { type: "rejected"; session_id: string | null; reason: string }
  | { type: "sdp"; session_id: string; sdp: string; mac: string }
  | { type: "candidate"; session_id: string; candidate: string }
  | { type: "hangup"; session_id: string }
  | { type: "error"; message: string };

const DEVICE_ID = /^[0-9]{9}$/;
const SESSION_ID = /^[0-9a-f-]{36}$/;
const MAX_FIELD = 64 * 1024;
/** A JSON `RTCIceCandidateInit` is a few hundred bytes. */
const MAX_CANDIDATE = 2048;

function str(v: unknown, max = 256): v is string {
  return typeof v === "string" && v.length > 0 && v.length <= max;
}

/**
 * Key-exchange messages, proofs and MACs: opaque to the server, which only
 * relays them (the password they are derived from never reaches it). All are
 * short lowercase hex.
 */
const HEX = /^[0-9a-f]{2,256}$/;
function hex(v: unknown): v is string {
  return typeof v === "string" && HEX.test(v);
}

/** Strict validation: anything unexpected is rejected, never coerced. */
export function parseClientMessage(raw: string): ClientMessage | null {
  let m: Record<string, unknown>;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return null;
    m = parsed as Record<string, unknown>;
  } catch {
    return null;
  }
  switch (m.type) {
    case "register":
      return str(m.device_id) && DEVICE_ID.test(m.device_id) && typeof m.protocol === "number"
        ? { type: "register", device_id: m.device_id, protocol: m.protocol }
        : null;
    case "connect":
      return str(m.device_id) && DEVICE_ID.test(m.device_id) && hex(m.hello) &&
        typeof m.protocol === "number"
        ? { type: "connect", device_id: m.device_id, hello: m.hello, protocol: m.protocol }
        : null;
    case "challenge":
      return str(m.session_id) && SESSION_ID.test(m.session_id) && hex(m.challenge)
        ? { type: "challenge", session_id: m.session_id, challenge: m.challenge }
        : null;
    case "proof":
    case "accept":
      return str(m.session_id) && SESSION_ID.test(m.session_id) && hex(m.proof)
        ? { type: m.type, session_id: m.session_id, proof: m.proof }
        : null;
    case "hangup":
      return str(m.session_id) && SESSION_ID.test(m.session_id)
        ? { type: "hangup", session_id: m.session_id }
        : null;
    case "reject":
      return str(m.session_id) && SESSION_ID.test(m.session_id) && typeof m.reason === "string"
        ? { type: "reject", session_id: m.session_id, reason: m.reason.slice(0, 256) }
        : null;
    case "sdp":
      return str(m.session_id) && SESSION_ID.test(m.session_id) && str(m.sdp, MAX_FIELD) && hex(m.mac)
        ? { type: "sdp", session_id: m.session_id, sdp: m.sdp, mac: m.mac }
        : null;
    case "candidate":
      return str(m.session_id) && SESSION_ID.test(m.session_id) && str(m.candidate, MAX_CANDIDATE)
        ? { type: "candidate", session_id: m.session_id, candidate: m.candidate }
        : null;
    default:
      return null;
  }
}
