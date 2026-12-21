import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { WebSocket } from "ws";
import { startServer } from "../src/server.js";

let server: ReturnType<typeof startServer>;
let url = "";

before(async () => {
  // Every test here connects from 127.0.0.1: the limit of attempts per address
  // has a test (and a server) of its own below.
  server = startServer({ port: 0, host: "127.0.0.1", connectRateLimit: 100, log: () => {} });
  url = `ws://127.0.0.1:${await server.ready}`;
});

after(async () => {
  await server.close();
});

/** Minimal client with an awaitable message queue. */
async function client(target = url) {
  const ws = new WebSocket(target);
  const queue: any[] = [];
  const waiters: ((m: any) => void)[] = [];
  ws.on("message", (d) => {
    const m = JSON.parse(d.toString());
    const w = waiters.shift();
    if (w) w(m);
    else queue.push(m);
  });
  await new Promise((r) => ws.once("open", r));
  return {
    send: (m: object) => ws.send(JSON.stringify(m)),
    next: () =>
      new Promise<any>((resolve, reject) => {
        const m = queue.shift();
        if (m) return resolve(m);
        const t = setTimeout(() => reject(new Error("timeout waiting for message")), 2000);
        waiters.push((msg) => {
          clearTimeout(t);
          resolve(msg);
        });
      }),
    close: () => ws.close(),
  };
}

/** Registers an agent and takes a viewer's request up to `connect_request`. */
async function pendingSession(deviceId: string) {
  const agent = await client();
  agent.send({ type: "register", device_id: deviceId, protocol: 3 });
  await agent.next();
  const viewer = await client();
  viewer.send({ type: "connect", device_id: deviceId, hello: "aa", protocol: 3 });
  const req = await agent.next();
  return { agent, viewer, id: req.session_id as string };
}

test("full session flow: register, connect, key exchange, accept, sdp relay, hangup", async () => {
  const agent = await client();
  agent.send({ type: "register", device_id: "123456789", protocol: 3 });
  assert.deepEqual(await agent.next(), { type: "registered", device_id: "123456789" });

  const viewer = await client();
  viewer.send({ type: "connect", device_id: "123456789", hello: "0a1b", protocol: 3 });
  const req = await agent.next();
  assert.deepEqual(req, { type: "connect_request", session_id: req.session_id, hello: "0a1b" });

  // The key exchange and both proofs are relayed as they are.
  agent.send({ type: "challenge", session_id: req.session_id, challenge: "2c3d" });
  assert.deepEqual(await viewer.next(), { type: "challenge", session_id: req.session_id, challenge: "2c3d" });
  viewer.send({ type: "proof", session_id: req.session_id, proof: "4e5f" });
  assert.deepEqual(await agent.next(), { type: "proof", session_id: req.session_id, proof: "4e5f" });
  agent.send({ type: "accept", session_id: req.session_id, proof: "6a7b" });
  assert.deepEqual(await viewer.next(), { type: "accepted", session_id: req.session_id, proof: "6a7b" });

  viewer.send({ type: "sdp", session_id: req.session_id, sdp: "offer", mac: "aa" });
  assert.deepEqual(await agent.next(), { type: "sdp", session_id: req.session_id, sdp: "offer", mac: "aa" });
  agent.send({ type: "sdp", session_id: req.session_id, sdp: "answer", mac: "bb" });
  assert.deepEqual(await viewer.next(), { type: "sdp", session_id: req.session_id, sdp: "answer", mac: "bb" });

  // Trickle ICE: candidates are relayed both ways, untouched.
  const candidate = JSON.stringify({ candidate: "candidate:1 1 udp 1 192.0.2.1 9 typ host" });
  viewer.send({ type: "candidate", session_id: req.session_id, candidate });
  assert.deepEqual(await agent.next(), { type: "candidate", session_id: req.session_id, candidate });
  agent.send({ type: "candidate", session_id: req.session_id, candidate });
  assert.deepEqual(await viewer.next(), { type: "candidate", session_id: req.session_id, candidate });

  viewer.send({ type: "hangup", session_id: req.session_id });
  assert.deepEqual(await agent.next(), { type: "hangup", session_id: req.session_id });
  assert.equal(server.stats().sessions, 0);
  agent.close();
  viewer.close();
});

test("clients speaking an older protocol are turned away", async () => {
  const agent = await client();
  agent.send({ type: "register", device_id: "333333333", protocol: 2 });
  assert.deepEqual(await agent.next(), { type: "error", message: "unsupported protocol 2" });
  const viewer = await client();
  viewer.send({ type: "connect", device_id: "333333333", hello: "aa", protocol: 2 });
  assert.equal((await viewer.next()).reason, "protocol mismatch");
  // A password is not something this server takes any more, whatever the version says.
  viewer.send({ type: "connect", device_id: "333333333", password: "secret12", protocol: 3 });
  assert.deepEqual(await viewer.next(), { type: "error", message: "invalid message" });
  agent.close();
  viewer.close();
});

test("each step of the key exchange is only taken from the side whose turn it is", async () => {
  const { agent, viewer, id } = await pendingSession("444444444");
  const unknown = { type: "error", message: "unknown session" };

  viewer.send({ type: "challenge", session_id: id, challenge: "aa" });
  assert.deepEqual(await viewer.next(), unknown);
  agent.send({ type: "proof", session_id: id, proof: "aa" });
  assert.deepEqual(await agent.next(), unknown);
  viewer.send({ type: "accept", session_id: id, proof: "aa" });
  assert.deepEqual(await viewer.next(), unknown);
  // No SDP before the agent has accepted: an unproven viewer gets nothing.
  viewer.send({ type: "sdp", session_id: id, sdp: "offer", mac: "aa" });
  assert.deepEqual(await viewer.next(), unknown);

  agent.send({ type: "accept", session_id: id, proof: "bb" });
  assert.deepEqual(await viewer.next(), { type: "accepted", session_id: id, proof: "bb" });
  // Once accepted, the exchange is over.
  agent.send({ type: "challenge", session_id: id, challenge: "cc" });
  assert.deepEqual(await agent.next(), unknown);
  [agent, viewer].forEach((c) => c.close());
});

test("key-exchange fields must be short hex: nothing else is relayed", async () => {
  const { agent, viewer, id } = await pendingSession("555555555");
  const invalid = { type: "error", message: "invalid message" };
  for (const challenge of ["", "XYZ", "aa bb", "a".repeat(300), 12]) {
    agent.send({ type: "challenge", session_id: id, challenge });
    assert.deepEqual(await agent.next(), invalid);
  }
  agent.send({ type: "accept", session_id: id });
  assert.deepEqual(await agent.next(), invalid, "an accept without the agent's proof is not one");
  [agent, viewer].forEach((c) => c.close());
});

test("offline device is rejected", async () => {
  const viewer = await client();
  viewer.send({ type: "connect", device_id: "999999999", hello: "aa", protocol: 3 });
  const m = await viewer.next();
  assert.equal(m.type, "rejected");
  assert.equal(m.reason, "device offline");
  viewer.close();
});

test("sdp and candidates cannot be injected into a session by a third party", async () => {
  const { agent, viewer, id } = await pendingSession("222222222");
  const req = { session_id: id };
  agent.send({ type: "accept", session_id: req.session_id, proof: "aa" });
  await viewer.next();

  const attacker = await client();
  attacker.send({ type: "sdp", session_id: req.session_id, sdp: "evil", mac: "aa" });
  assert.deepEqual(await attacker.next(), { type: "error", message: "unknown session" });
  attacker.send({ type: "candidate", session_id: req.session_id, candidate: "evil" });
  assert.deepEqual(await attacker.next(), { type: "error", message: "unknown session" });
  attacker.send({ type: "proof", session_id: req.session_id, proof: "aa" });
  assert.deepEqual(await attacker.next(), { type: "error", message: "unknown session" });
  attacker.send({ type: "register", device_id: "222222222", protocol: 3 });
  assert.deepEqual(await attacker.next(), { type: "error", message: "device_id already online" });
  [agent, viewer, attacker].forEach((c) => c.close());
});

test("malformed messages are rejected and connect attempts are rate limited", async () => {
  // Dedicated server: the limit is per IP and other tests share 127.0.0.1.
  const limited = startServer({ port: 0, host: "127.0.0.1", connectRateLimit: 5, log: () => {} });
  const c = await client(`ws://127.0.0.1:${await limited.ready}`);
  c.send({ type: "register", device_id: "not-digits", protocol: 3 });
  assert.equal((await c.next()).type, "error");
  for (let i = 0; i < 5; i++) {
    c.send({ type: "connect", device_id: "999999999", hello: "aa", protocol: 3 });
    assert.equal((await c.next()).reason, "device offline");
  }
  c.send({ type: "connect", device_id: "999999999", hello: "aa", protocol: 3 });
  assert.equal((await c.next()).reason, "too many attempts");
  c.close();
  await limited.close();
});
