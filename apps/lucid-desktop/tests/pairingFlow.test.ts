// Unit tests for the Phase 2 pairing helpers behind the Share Invite modal's
// Spoken Code / Nearby tabs, the Join box, and the 6-digit SAS sheet.
// Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  detectJoinInputKind,
  findPairSession,
  formatSasCode,
  inviteLinkForDaemon,
  isPairSessionTerminal,
  nearbyDeviceName,
  nearbyUnavailableMessage,
  normalizeSpokenCode,
  pairAttemptsLabel,
  pairCountdownLabel,
  pairFailureMessage,
  pickSasSession,
  sasAcceptsMutual,
  sasShareBackDefault,
  visibleNearbyPeers,
  type NearbyPeer,
  type PairSessionInfo,
} from "../src/lib/api.ts";

// A realistic-length base64url invite token (lucidd's are several hundred chars).
const TOKEN = "eyJkZXNjcmlwdG9yIjp7InNjaGVtYSI6MSwiaXNzdWVyIjoiYWJjZGVmIn19".repeat(4);

describe("detectJoinInputKind", () => {
  test("spoken codes with hyphens, spaces, underscores and any casing", () => {
    for (const raw of [
      "742-coral-pine",
      "742 coral pine",
      " 742-CORAL-PINE ",
      "742_coral_pine",
      "742 - coral - pine",
      "\t742-Coral pine\n",
    ]) {
      assert.equal(detectJoinInputKind(raw), "spoken_code", raw);
    }
  });

  test("every link form lucidd accepts", () => {
    for (const raw of [
      `https://phasebased.net/join#${TOKEN}`,
      `https://phasebased.net/join/#${TOKEN}`,
      `https://phasebased.net/join.html#${TOKEN}`,
      `lucid://join/${TOKEN}`,
      `  https://phasebased.net/join#${TOKEN.slice(0, 40)}\n ${TOKEN.slice(40)}  `,
      '{"descriptor":{"schema":1}}',
    ]) {
      assert.equal(detectJoinInputKind(raw), "invite_link", raw);
    }
  });

  test("a bare base64url invite token is an invite", () => {
    assert.equal(detectJoinInputKind(TOKEN), "invite_link");
  });

  test("garbage, empty and partial input is unknown", () => {
    for (const raw of [
      "",
      "   ",
      "hello there",
      "742",
      "742-coral",
      "742-coral-pine-extra",
      "74-coral-pine",
      "7421-coral-pine",
      "742-c0ral-pine",
      "lucid://join/",
      "https://phasebased.net/join#",
      "https://evil.example/join#abc",
      "short_token-123",
    ]) {
      assert.equal(detectJoinInputKind(raw), "unknown", JSON.stringify(raw));
    }
  });
});

describe("inviteLinkForDaemon", () => {
  test("strips the whitespace chat apps add", () => {
    assert.equal(
      inviteLinkForDaemon(`  https://phasebased.net/join#${TOKEN.slice(0, 10)}\n${TOKEN.slice(10)} `),
      `https://phasebased.net/join#${TOKEN}`,
    );
  });

  test("wraps a bare token in the deep link lucidd parses", () => {
    assert.equal(inviteLinkForDaemon(` ${TOKEN} `), `lucid://join/${TOKEN}`);
  });

  test("leaves full links untouched", () => {
    assert.equal(inviteLinkForDaemon(`lucid://join/${TOKEN}`), `lucid://join/${TOKEN}`);
  });
});

describe("normalizeSpokenCode", () => {
  test("lowercase NNN-word-word whatever was typed", () => {
    assert.equal(normalizeSpokenCode("742-coral-pine"), "742-coral-pine");
    assert.equal(normalizeSpokenCode(" 742 CORAL  Pine "), "742-coral-pine");
    assert.equal(normalizeSpokenCode("742_coral - pine"), "742-coral-pine");
  });
});

describe("formatSasCode", () => {
  test("groups six digits as 3 + 3", () => {
    assert.equal(formatSasCode("482917"), "482 917");
    assert.equal(formatSasCode(" 482-917 "), "482 917");
    assert.equal(formatSasCode("000042"), "000 042");
  });

  test("anything that isn't six digits is shown as is, never padded or invented", () => {
    assert.equal(formatSasCode("48291"), "48291");
    assert.equal(formatSasCode(null), "");
    assert.equal(formatSasCode(undefined), "");
  });
});

describe("pairCountdownLabel and pairAttemptsLabel", () => {
  const now = 1_000_000_000_000; // ms

  test("m:ss, rounding down, never negative", () => {
    assert.equal(pairCountdownLabel(now / 1000 + 300, now), "5:00");
    assert.equal(pairCountdownLabel(now / 1000 + 299.9, now), "4:59");
    assert.equal(pairCountdownLabel(now / 1000 + 9, now), "0:09");
    assert.equal(pairCountdownLabel(now / 1000 - 5, now), "0:00");
    assert.equal(pairCountdownLabel(null, now), null);
    assert.equal(pairCountdownLabel(Number.NaN, now), null);
  });

  test("tries left", () => {
    assert.equal(pairAttemptsLabel(3), "3 tries left");
    assert.equal(pairAttemptsLabel(1), "1 try left");
    assert.equal(pairAttemptsLabel(0), "No tries left");
    assert.equal(pairAttemptsLabel(null), null);
    assert.equal(pairAttemptsLabel(undefined), null);
  });
});

function nearby(
  peer_id: string,
  label: string,
  enrollment_direction: NearbyPeer["enrollment_direction"],
): NearbyPeer {
  return {
    peer_id,
    fingerprint: peer_id.toUpperCase(),
    label,
    addresses: [],
    already_enrolled: enrollment_direction !== "none",
    enrollment_direction,
  };
}

describe("visibleNearbyPeers", () => {
  test("hides devices already paired both ways and keeps none/inbound/outbound", () => {
    const peers = [
      nearby("a", "Studio", "mutual"),
      nearby("b", "Laptop", "inbound"),
      nearby("c", "Mini", "none"),
      nearby("d", "Desk", "outbound"),
    ];
    assert.deepEqual(
      visibleNearbyPeers(peers).map((peer) => peer.peer_id),
      ["c", "d", "b"],
    );
  });

  test("unpaired devices first, then one-way, each alphabetical", () => {
    const peers = [
      nearby("p1", "Zed", "none"),
      nearby("p2", "Alpha", "outbound"),
      nearby("p3", "Beta", "none"),
      nearby("p4", "Alpha", "inbound"),
    ];
    assert.deepEqual(
      visibleNearbyPeers(peers).map((peer) => peer.peer_id),
      ["p3", "p1", "p2", "p4"],
    );
  });

  test("does not reorder the caller's array, and tolerates no list", () => {
    const peers = [nearby("b", "B", "none"), nearby("a", "A", "none")];
    visibleNearbyPeers(peers);
    assert.deepEqual(peers.map((peer) => peer.peer_id), ["b", "a"]);
    assert.deepEqual(visibleNearbyPeers(null), []);
    assert.deepEqual(visibleNearbyPeers(undefined), []);
  });
});

describe("nearbyDeviceName", () => {
  test("drops the fingerprint suffix shown on its own line", () => {
    assert.equal(nearbyDeviceName("Michael's MacBook · A1B2-C3D4", "A1B2-C3D4"), "Michael's MacBook");
    assert.equal(nearbyDeviceName("LUCID · A1B2-C3D4", "A1B2-C3D4"), "LUCID");
  });

  test("keeps labels without that suffix, and never empties a bare fingerprint label", () => {
    assert.equal(nearbyDeviceName("Studio Mac", "A1B2-C3D4"), "Studio Mac");
    assert.equal(nearbyDeviceName("Studio · Other", "A1B2-C3D4"), "Studio · Other");
    assert.equal(nearbyDeviceName(" · A1B2-C3D4", "A1B2-C3D4"), "· A1B2-C3D4");
    assert.equal(nearbyDeviceName("Studio Mac", null), "Studio Mac");
    assert.equal(nearbyDeviceName(null, "A1B2-C3D4"), "");
  });
});

describe("nearbyUnavailableMessage", () => {
  test("names Tor mode honestly", () => {
    assert.equal(nearbyUnavailableMessage("tor_mode"), "Nearby Wi-Fi pairing is disabled in Tor mode");
    assert.match(nearbyUnavailableMessage("outbound_only"), /outbound-only/);
    assert.equal(nearbyUnavailableMessage(null), "Nearby Wi-Fi pairing isn't available right now");
  });
});

function session(overrides: Partial<PairSessionInfo> & Pick<PairSessionInfo, "session_id">): PairSessionInfo {
  return {
    mode: "sas",
    role: "responder",
    state: "awaiting_confirm",
    mutual_requested: true,
    expires_at: 2_000,
    ...overrides,
  };
}

describe("pickSasSession", () => {
  test("only SAS sessions waiting on a code comparison or the other device", () => {
    const sessions = [
      session({ session_id: "pake", mode: "pake", state: "awaiting_confirm" }),
      session({ session_id: "waiting-peer", state: "waiting_peer" }),
      session({ session_id: "done", state: "completed" }),
      session({ session_id: "failed", state: "failed" }),
    ];
    assert.equal(pickSasSession(sessions), null);
    const remote = session({ session_id: "remote", state: "waiting_remote_confirm" });
    assert.equal(pickSasSession([...sessions, remote])?.session_id, "remote");
  });

  test("a session needing this device's approval wins, then the soonest to expire", () => {
    const sessions = [
      session({ session_id: "remote", state: "waiting_remote_confirm", expires_at: 100 }),
      session({ session_id: "later", state: "awaiting_confirm", expires_at: 900 }),
      session({ session_id: "sooner", state: "awaiting_confirm", expires_at: 500 }),
    ];
    assert.equal(pickSasSession(sessions)?.session_id, "sooner");
  });

  test("skips sessions already dismissed or finished here", () => {
    const sessions = [
      session({ session_id: "seen", state: "awaiting_confirm" }),
      session({ session_id: "fresh", state: "awaiting_confirm", expires_at: 3_000 }),
    ];
    assert.equal(pickSasSession(sessions, new Set(["seen"]))?.session_id, "fresh");
    assert.equal(pickSasSession(sessions, new Set(["seen", "fresh"])), null);
    assert.equal(pickSasSession(null), null);
  });
});

describe("SAS share-back", () => {
  test("an inbound request starts as One-Way Guest; the initiator keeps the role it chose", () => {
    assert.equal(sasShareBackDefault(session({ session_id: "in", role: "responder" })), false);
    assert.equal(sasShareBackDefault(session({ session_id: "out", role: "initiator" })), true);
  });

  test("a responder makes a Mutual Circle only by ticking share-back, never in client mode", () => {
    const inbound = session({ session_id: "in", role: "responder", mutual_requested: true });
    assert.equal(sasAcceptsMutual(inbound, sasShareBackDefault(inbound), false), false);
    assert.equal(sasAcceptsMutual(inbound, true, false), true);
    assert.equal(sasAcceptsMutual(inbound, true, true), false);
  });

  test("the initiator's request decides for it, and One-Way stays One-Way", () => {
    const outbound = session({ session_id: "out", role: "initiator", mutual_requested: true });
    assert.equal(sasAcceptsMutual(outbound, false, false), true);
    const oneWay = session({ session_id: "one", role: "responder", mutual_requested: false });
    assert.equal(sasAcceptsMutual(oneWay, true, false), false);
    assert.equal(sasAcceptsMutual({ ...outbound, mutual_requested: false }, true, false), false);
  });
});

describe("findPairSession and isPairSessionTerminal", () => {
  test("finds a tracked session by id", () => {
    const sessions = [session({ session_id: "a" }), session({ session_id: "b", mode: "pake" })];
    assert.equal(findPairSession(sessions, "b")?.mode, "pake");
    assert.equal(findPairSession(sessions, "zzz"), null);
    assert.equal(findPairSession(sessions, null), null);
    assert.equal(findPairSession(undefined, "a"), null);
  });

  test("terminal states", () => {
    for (const state of ["completed", "failed", "cancelled", "burned", "expired"] as const) {
      assert.equal(isPairSessionTerminal(state), true, state);
    }
    for (const state of ["waiting_peer", "awaiting_confirm", "waiting_remote_confirm"] as const) {
      assert.equal(isPairSessionTerminal(state), false, state);
    }
  });
});

describe("pairFailureMessage", () => {
  test("a wrong spoken code tells the joiner to check it, preferring lucidd's own reason", () => {
    assert.equal(
      pairFailureMessage({ state: "failed" }, "joiner"),
      "That code didn't work. Check it with the inviter and try again.",
    );
    assert.equal(pairFailureMessage({ state: "failed", message: " Wrong code " }, "joiner"), "Wrong code");
  });

  test("burned and expired codes say what to do next on each side", () => {
    assert.equal(
      pairFailureMessage({ state: "burned" }, "joiner"),
      "This code was locked after too many wrong tries. Ask for a new one.",
    );
    assert.equal(pairFailureMessage({ state: "burned" }, "inviter"), "This code was locked after too many wrong tries.");
    assert.equal(pairFailureMessage({ state: "expired" }, "joiner"), "This code expired. Ask for a new one.");
    assert.equal(pairFailureMessage({ state: "expired" }, "inviter"), "This code expired before anyone used it.");
    assert.equal(pairFailureMessage({ state: "expired" }, "nearby"), "This pairing request expired.");
  });

  test("cancellation", () => {
    assert.equal(
      pairFailureMessage({ state: "cancelled" }, "joiner"),
      "The inviter cancelled this code. Ask for a new one.",
    );
    assert.equal(pairFailureMessage({ state: "cancelled" }, "nearby"), "Pairing was cancelled.");
  });
});
