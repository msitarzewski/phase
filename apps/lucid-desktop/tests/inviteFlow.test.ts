// Unit tests for the invite / join / sharing helpers behind the Share Invite
// modal, the Join stepper, new-join toasts and Settings → Sharing.
// Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  inviteExpiryLabel,
  inviteShareLink,
  matchInviteJoin,
  newRecentJoins,
  normalizeInviteInput,
  recentJoinKey,
  sharingAudience,
  sharingSummary,
  type RecentJoinEvent,
  type SharingSnapshot,
} from "../src/lib/api.ts";

describe("normalizeInviteInput", () => {
  test("strips padding and line wraps chat apps add to long links", () => {
    assert.equal(
      normalizeInviteInput("  https://phasebased.net/join#abc\n def\t \n"),
      "https://phasebased.net/join#abcdef",
    );
    assert.equal(normalizeInviteInput("lucid://join/xyz"), "lucid://join/xyz");
  });

  test("blank input normalizes to empty", () => {
    assert.equal(normalizeInviteInput(" \n\t "), "");
  });
});

describe("inviteShareLink", () => {
  test("prefers the https universal link", () => {
    assert.equal(
      inviteShareLink({
        invitation: "lucid://join/abc",
        universal_url: "https://phasebased.net/join#abc",
      }),
      "https://phasebased.net/join#abc",
    );
  });

  test("falls back to the raw deep link when no universal link was minted", () => {
    assert.equal(inviteShareLink({ invitation: "lucid://join/abc" }), "lucid://join/abc");
    assert.equal(inviteShareLink({ invitation: "lucid://join/abc", universal_url: "  " }), "lucid://join/abc");
  });
});

describe("newRecentJoins", () => {
  const a: RecentJoinEvent = { peer_id: "peer-a", mutual: true, joined_at: 100 };
  const b: RecentJoinEvent = { peer_id: "peer-b", mutual: false, joined_at: 300 };
  const c: RecentJoinEvent = { peer_id: "peer-c", mutual: true, joined_at: 200 };

  test("reports only unseen joins, oldest first", () => {
    const seen = new Set([recentJoinKey(a)]);
    assert.deepEqual(newRecentJoins(seen, [b, a, c]), [c, b]);
  });

  test("a primed seen set makes the launch snapshot silent", () => {
    const launch = [a, b];
    const seen = new Set(launch.map(recentJoinKey));
    assert.deepEqual(newRecentJoins(seen, launch), []);
  });

  test("the same peer re-joining later counts as new", () => {
    const again: RecentJoinEvent = { ...a, joined_at: 900 };
    assert.deepEqual(newRecentJoins(new Set([recentJoinKey(a)]), [a, again]), [again]);
  });

  test("a daemon without join tracking reports nothing", () => {
    assert.deepEqual(newRecentJoins(new Set(), undefined), []);
    assert.deepEqual(newRecentJoins(new Set(), null), []);
  });
});

describe("matchInviteJoin", () => {
  const aliceJoin: RecentJoinEvent = {
    invitation_id: "00000000000000000000000000000001",
    peer_id: "peer-alice",
    mutual: true,
    joined_at: 200,
  };
  const bobJoin: RecentJoinEvent = {
    invitation_id: "00000000000000000000000000000002",
    peer_id: "peer-bob",
    mutual: true,
    joined_at: 201,
  };

  test("matches strictly by invitation_id and ignores unrelated invites redeemed while waiting", () => {
    const bobInvite = { invitation_id: bobJoin.invitation_id };
    assert.equal(matchInviteJoin(bobInvite, [], [aliceJoin]), null);
    assert.deepEqual(matchInviteJoin(bobInvite, [], [bobJoin, aliceJoin]), bobJoin);
  });

  test("recentJoinKey uses invitation_id when present so same-second joins never collide", () => {
    const first: RecentJoinEvent = { invitation_id: "inv-1", peer_id: "peer-a", mutual: true, joined_at: 500 };
    const second: RecentJoinEvent = { invitation_id: "inv-2", peer_id: "peer-a", mutual: true, joined_at: 500 };
    assert.notEqual(recentJoinKey(first), recentJoinKey(second));
  });

  test("falls back to baseline recency diff only for older daemons without invitation_id", () => {
    const legacyOld: RecentJoinEvent = { peer_id: "peer-old", mutual: false, joined_at: 100 };
    const legacyNew: RecentJoinEvent = { peer_id: "peer-new", mutual: true, joined_at: 200 };
    assert.deepEqual(
      matchInviteJoin({}, [recentJoinKey(legacyOld)], [legacyNew, legacyOld]),
      legacyNew,
    );
    assert.equal(matchInviteJoin({}, [recentJoinKey(legacyOld)], [legacyOld]), null);
  });
});

describe("inviteExpiryLabel", () => {
  const now = 1_000_000_000_000; // ms

  test("rounds minutes down so it never overstates time left", () => {
    assert.equal(inviteExpiryLabel(now / 1000 + 1799, now), "Expires in 29 min");
    assert.equal(inviteExpiryLabel(now / 1000 + 28 * 60 + 59, now), "Expires in 28 min");
  });

  test("seconds, hours and expiry", () => {
    assert.equal(inviteExpiryLabel(now / 1000 + 45, now), "Expires in 45 s");
    assert.equal(inviteExpiryLabel(now / 1000 + 3 * 3600 + 5, now), "Expires in 3 h");
    assert.equal(inviteExpiryLabel(now / 1000, now), "Expired");
    assert.equal(inviteExpiryLabel(now / 1000 - 60, now), "Expired");
  });

  test("unknown expiry has no label", () => {
    assert.equal(inviteExpiryLabel(null, now), null);
    assert.equal(inviteExpiryLabel(undefined, now), null);
    assert.equal(inviteExpiryLabel(Number.NaN, now), null);
  });
});

describe("sharing audience and summary", () => {
  const base: SharingSnapshot = {
    providing: false,
    paused: false,
    publicDonate: false,
    gpuPooling: false,
    sharedModelCount: 0,
    sharedModelSize: null,
    circleDeviceCount: 0,
  };

  test("audience follows providing and public donation", () => {
    assert.equal(sharingAudience(base), "private");
    assert.equal(sharingAudience({ ...base, providing: true }), "circle");
    assert.equal(sharingAudience({ ...base, providing: true, publicDonate: true }), "circle");
    assert.equal(sharingAudience({ ...base, publicDonate: true }), "public_only");
  });

  test("private", () => {
    assert.equal(sharingSummary(base), "Right now: private — only you use this computer");
  });

  test("circle sharing with models, devices and sizes", () => {
    assert.equal(
      sharingSummary({
        ...base,
        providing: true,
        sharedModelCount: 2,
        sharedModelSize: "14 GB",
        circleDeviceCount: 2,
      }),
      "Right now: sharing 2 models (14 GB) with 2 Circle devices · Public Pool off",
    );
    assert.equal(
      sharingSummary({ ...base, providing: true, sharedModelCount: 1, circleDeviceCount: 1, publicDonate: true }),
      "Right now: sharing 1 model with 1 Circle device · Public Pool on",
    );
  });

  test("circle sharing that shares nothing yet says so", () => {
    assert.equal(
      sharingSummary({ ...base, providing: true }),
      "Right now: Circle sharing on, no models chosen yet · no devices paired yet · Public Pool off",
    );
    assert.equal(
      sharingSummary({ ...base, providing: true, sharedModelCount: 2, sharedModelSize: "14 GB" }),
      "Right now: sharing 2 models (14 GB) with your Circle · no devices paired yet · Public Pool off",
    );
  });

  test("GPU pooling is mentioned only while on", () => {
    assert.equal(
      sharingSummary({ ...base, providing: true, sharedModelCount: 3, circleDeviceCount: 2, gpuPooling: true }),
      "Right now: sharing 3 models with 2 Circle devices · GPU pooling on · Public Pool off",
    );
  });

  test("a manual pause overrides what would be shared", () => {
    assert.equal(
      sharingSummary({ ...base, providing: true, paused: true, sharedModelCount: 2 }),
      "Right now: paused — nobody else can run jobs here until you resume",
    );
    // Pausing a private device changes nothing anyone else can see.
    assert.equal(sharingSummary({ ...base, paused: true }), "Right now: private — only you use this computer");
  });

  test("legacy public-only donation is reported truthfully", () => {
    assert.equal(
      sharingSummary({ ...base, publicDonate: true }),
      "Right now: not sharing with your Circle · Public Pool on",
    );
  });
});
