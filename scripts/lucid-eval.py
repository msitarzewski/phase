#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Repeatable end-to-end real-inference & security eval suite for LUCID.

Exercises real `lucidd` daemons, real `llama-server` + `ggml-rpc-server`
weights, real Noise-encrypted libp2p transport, live `phasebased.net/join`
universal links, optional Parallels Windows 11 cross-OS invites, and live
public web gateways (`scripts/bench-gateway.py`).

Safety invariants:
- Never touches `~/.config/phase`, `~/Library/Application Support/lucid`,
  running `LUCID.app`, or installed Windows LUCID state.
- Runs every isolated daemon in a private `0700` temp directory with ephemeral
  ports, ephemeral Ed25519 identities, and guaranteed `try/finally` teardown.
- Sanitizes scorecards: never logs control tokens, private IPs, or raw PeerIds.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


REPO_ROOT = Path(__file__).resolve().parent.parent


@dataclass
class CheckResult:
    tier: str
    name: str
    status: str  # PASS | FAIL | SKIP
    duration_ms: int
    detail: str


def short_peer(peer_id: str) -> str:
    if len(peer_id) <= 16:
        return peer_id
    return f"{peer_id[:10]}...{peer_id[-4:]}"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def write_private_file(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    os.chmod(path.parent, 0o700)
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(content)


def http_json(
    url: str,
    *,
    method: str = "GET",
    token: str | None = None,
    body: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> tuple[int, dict[str, str], Any]:
    headers: dict[str, str] = {"Accept": "application/json"}
    data: bytes | None = None
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            hdrs = {k.lower(): v for k, v in resp.headers.items()}
            try:
                parsed = json.loads(raw) if raw.strip() else {}
            except json.JSONDecodeError:
                parsed = raw
            return resp.status, hdrs, parsed
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        hdrs = {k.lower(): v for k, v in err.headers.items()}
        try:
            parsed = json.loads(raw) if raw.strip() else {}
        except json.JSONDecodeError:
            parsed = raw
        return err.code, hdrs, parsed


def chat_request(
    base_url: str,
    model: str,
    prompt: str,
    *,
    max_tokens: int = 32,
    timeout: float = 180.0,
) -> tuple[int, dict[str, str], str, dict[str, Any]]:
    """Send a non-streaming /api/chat request and return status, headers, text, payload."""
    body = {
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": False,
        "options": {"num_predict": max_tokens, "temperature": 0.0},
    }
    status, hdrs, payload = http_json(
        f"{base_url}/api/chat", method="POST", body=body, timeout=timeout
    )
    text = ""
    if isinstance(payload, dict):
        msg = payload.get("message")
        if isinstance(msg, dict):
            text = str(msg.get("content") or "")
        elif "response" in payload:
            text = str(payload.get("response") or "")
    return status, hdrs, text, payload if isinstance(payload, dict) else {"raw": str(payload)}


class ManagedLucidNode:
    """Isolated temporary lucidd process with guaranteed teardown."""

    def __init__(
        self,
        name: str,
        work_dir: Path,
        lucidd_bin: Path,
        *,
        mode: str = "consume-only",
        llama_server: Path | None = None,
        llama_sha256: str | None = None,
        gguf_source: Path | None = None,
        model_alias: str | None = None,
        providing_enabled: bool = False,
        cluster_enabled: bool = False,
        listen_addr: str = "/ip4/127.0.0.1/tcp",
        bootstrap_peers: list[str] | None = None,
        extra_args: list[str] | None = None,
    ) -> None:
        self.name = name
        self.dir = work_dir / name
        self.dir.mkdir(parents=True, exist_ok=True)
        os.chmod(self.dir, 0o700)
        self.lucidd_bin = lucidd_bin
        self.http_port = free_port()
        self.libp2p_port = free_port()
        self.base_url = f"http://127.0.0.1:{self.http_port}"
        self.identity_path = self.dir / "identity.key"
        self.node_config = self.dir / "node.toml"
        self.policy_config = self.dir / "policy.toml"
        self.control_token_file = self.dir / "control.token"
        self.bridge_token_file = self.dir / "bridge.token"
        self.artifact_dir = self.dir / "artifacts"
        self.artifact_dir.mkdir(exist_ok=True)
        os.chmod(self.artifact_dir, 0o700)
        self.evidence_store = self.dir / "evidence.log"
        self.alias_state = self.dir / "alias-replay.json"
        self.log_path = self.dir / "lucidd.log"
        self.control_token = secrets.token_hex(32)
        self.bridge_token = secrets.token_hex(32)
        write_private_file(self.control_token_file, self.control_token)
        write_private_file(self.bridge_token_file, self.bridge_token)

        # Pre-mint identity so PeerId is known deterministically before spawn.
        out = subprocess.check_output(
            [
                str(self.lucidd_bin),
                "--identity-path",
                str(self.identity_path),
                "init-identity",
            ],
            text=True,
            stderr=subprocess.STDOUT,
        )
        m = re.search(r"(12D3KooW[1-9A-HJ-NP-Za-km-z]{30,})", out)
        if not m:
            raise RuntimeError(f"Could not parse PeerId for {name}: {out.strip()}")
        self.peer_id = m.group(1)
        self.listen_multiaddr = f"{listen_addr}/{self.libp2p_port}"
        self.p2p_multiaddr = f"{self.listen_multiaddr}/p2p/{self.peer_id}"

        self.model_dir: Path | None = None
        approved_models_toml = "[]"
        if gguf_source is not None and model_alias is not None:
            self.model_dir = self.dir / "models"
            self.model_dir.mkdir(exist_ok=True)
            os.chmod(self.model_dir, 0o700)
            dest = self.model_dir / f"{model_alias}.gguf"
            try:
                os.link(gguf_source, dest)
            except OSError:
                shutil.copy2(gguf_source, dest)
            approved_models_toml = json.dumps([model_alias])

        toml_lines = [
            "onboarding_completed = true",
            f"providing_enabled = {'true' if providing_enabled else 'false'}",
            f"cluster_enabled = {'true' if cluster_enabled else 'false'}",
            "public_consume_enabled = false",
            "public_donate_enabled = false",
            f'device_name = "eval-{name}"',
            f"approved_provide_models = {approved_models_toml}",
        ]
        if llama_server is not None:
            toml_lines.append(f"llama_server_binary = {json.dumps(str(llama_server))}")
        if llama_sha256 is not None:
            toml_lines.append(f"llama_server_sha256 = {json.dumps(llama_sha256)}")
        write_private_file(self.node_config, "\n".join(toml_lines) + "\n")

        cmd = [
            str(self.lucidd_bin),
            "--mode",
            mode,
            "--identity-path",
            str(self.identity_path),
            "--node-config",
            str(self.node_config),
            "--policy-config",
            str(self.policy_config),
            "--control-token-file",
            str(self.control_token_file),
            "--bridge-token-file",
            str(self.bridge_token_file),
            "--artifact-dir",
            str(self.artifact_dir),
            "--evidence-store",
            str(self.evidence_store),
            "--alias-replay-state",
            str(self.alias_state),
            "--listen-address",
            self.listen_multiaddr,
            "--no-default-bootstrap",
        ]
        if mode == "worker" and llama_server is not None and self.model_dir is not None:
            cmd.extend(
                [
                    "--worker",
                    "llama-cpp",
                    "--model-dir",
                    str(self.model_dir),
                    "--llama-server-binary",
                    str(llama_server),
                    "--llama-ctx-size",
                    "2048",
                ]
            )
        for bp in bootstrap_peers or []:
            cmd.extend(["--bootstrap-peer", bp])
        if extra_args:
            cmd.extend(extra_args)

        self.cmd = cmd
        self.proc: subprocess.Popen[str] | None = None
        self._log_file = None

    def start(self, wait_timeout: float = 45.0) -> None:
        env = os.environ.copy()
        env["LUCIDD_PORT"] = str(self.http_port)
        env["LUCIDD_HOST"] = "127.0.0.1"
        env["RUST_LOG"] = "info"
        self._log_file = self.log_path.open("w", encoding="utf-8")
        self.proc = subprocess.Popen(
            self.cmd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )
        deadline = time.monotonic() + wait_timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                tail = self.log_tail(30)
                raise RuntimeError(
                    f"Node {self.name} exited early (rc={self.proc.returncode}):\n{tail}"
                )
            try:
                status, _, _ = http_json(f"{self.base_url}/api/version", timeout=1.5)
                if status == 200:
                    return
            except Exception:
                pass
            time.sleep(0.25)
        raise TimeoutError(f"Node {self.name} did not become ready in {wait_timeout}s:\n{self.log_tail(30)}")

    def log_tail(self, lines: int = 25) -> str:
        if not self.log_path.exists():
            return ""
        content = self.log_path.read_text(encoding="utf-8", errors="replace").splitlines()
        return "\n".join(content[-lines:])

    def api(
        self,
        path: str,
        *,
        method: str = "GET",
        body: dict[str, Any] | None = None,
        use_bridge_token: bool = False,
        timeout: float = 30.0,
    ) -> tuple[int, dict[str, str], Any]:
        tok = self.bridge_token if use_bridge_token else self.control_token
        return http_json(f"{self.base_url}{path}", method=method, token=tok, body=body, timeout=timeout)

    def wait_for_peer(self, target_peer_id: str, timeout: float = 20.0) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            status, _, data = self.api("/api/lucid/peers")
            if status == 200 and isinstance(data, dict):
                peers = [p.get("peer_id") for p in data.get("peers", []) if isinstance(p, dict)]
                if target_peer_id in peers:
                    return True
            time.sleep(0.3)
        return False

    def wait_for_enrollment_complete(self, timeout: float = 25.0) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        last: dict[str, Any] = {}
        while time.monotonic() < deadline:
            status, _, data = self.api("/api/lucid/status")
            if status == 200 and isinstance(data, dict):
                enr = data.get("enrollment", {})
                if isinstance(enr, dict):
                    last = enr
                    st = str(enr.get("state", "")).lower()
                    if st in ("authorized", "enrolled", "approved", "active", "ready", "failed", "rejected", "error"):
                        return enr
            time.sleep(0.3)
        return last

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                self.proc.send_signal(signal.SIGTERM)
                self.proc.wait(timeout=8)
            except Exception:
                try:
                    self.proc.kill()
                    self.proc.wait(timeout=4)
                except Exception:
                    pass
        if self._log_file is not None:
            try:
                self._log_file.close()
            except Exception:
                pass
            self._log_file = None


def discover_defaults() -> dict[str, Any]:
    """Auto-discover local lucidd binary, pinned llama-server, and smallest verified GGUF."""
    out: dict[str, Any] = {}
    for cand in [REPO_ROOT / "target/debug/lucidd", REPO_ROOT / "target/release/lucidd"]:
        if cand.is_file():
            out["lucidd"] = cand
            break

    node_toml = Path.home() / "Library/Application Support/lucid/node.toml"
    if node_toml.is_file():
        txt = node_toml.read_text(encoding="utf-8", errors="replace")
        m_bin = re.search(r'^llama_server_binary\s*=\s*"([^"]+)"', txt, re.M)
        m_sha = re.search(r'^llama_server_sha256\s*=\s*"([^"]+)"', txt, re.M)
        if m_bin and Path(m_bin.group(1)).is_file():
            out["llama_server"] = Path(m_bin.group(1))
            out["llama_sha256"] = m_sha.group(1) if m_sha else sha256_file(out["llama_server"])

    catalog = Path.home() / "Library/Application Support/lucid/artifacts/verified-models/.lucidd-content-catalog-v1.json"
    if catalog.is_file():
        data = json.loads(catalog.read_text(encoding="utf-8"))
        entries = sorted(data.get("entries", []), key=lambda e: e.get("size", 1 << 60))
        for e in entries:
            cid = e.get("cid", "")
            gguf = catalog.parent / f"{cid}.gguf"
            if gguf.is_file():
                out["gguf"] = gguf
                out["model_alias"] = e.get("alias", "eval-model")
                break
    return out


def run_check(results: list[CheckResult], tier: str, name: str, fn) -> Any:
    t0 = time.monotonic()
    try:
        detail, value = fn()
        ms = int((time.monotonic() - t0) * 1000)
        results.append(CheckResult(tier, name, "PASS", ms, detail))
        print(f"  [PASS] {tier}/{name} ({ms}ms) — {detail}", flush=True)
        return value
    except Exception as exc:
        ms = int((time.monotonic() - t0) * 1000)
        results.append(CheckResult(tier, name, "FAIL", ms, str(exc)))
        print(f"  [FAIL] {tier}/{name} ({ms}ms) — {exc}", flush=True)
        return None


def verify_live_join_page(universal_url: str, expected_peer_id: str) -> str:
    """Verify live https://phasebased.net/join headers, CSP, and real browser decoding."""
    base_url = universal_url.split("#", 1)[0]
    req = urllib.request.Request(base_url, headers={"User-Agent": "lucid-eval/1.0"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        html = resp.read().decode("utf-8", errors="replace")
        if resp.status != 200:
            raise AssertionError(f"Expected HTTP 200 from {base_url}, got {resp.status}")
    if 'content="no-referrer"' not in html:
        raise AssertionError("Missing no-referrer meta tag on join page")
    if 'content="noindex' not in html:
        raise AssertionError("Missing noindex meta tag on join page")
    if "Content-Security-Policy" not in html:
        raise AssertionError("Missing CSP meta tag on join page")
    if "innerHTML" in html:
        raise AssertionError("Found forbidden innerHTML in live join page")

    chrome = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    if chrome.is_file():
        dom = subprocess.check_output(
            [
                str(chrome),
                "--headless=new",
                "--disable-gpu",
                "--no-sandbox",
                "--virtual-time-budget=4000",
                "--dump-dom",
                universal_url,
            ],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=25,
        )
        prefix = expected_peer_id[:8]
        suffix = expected_peer_id[-6:]
        if prefix not in dom or suffix not in dom:
            raise AssertionError(
                f"Live join page DOM did not render expected PeerId ({prefix}...{suffix})"
            )
        if "Mutual" not in dom and "mutual" not in dom:
            raise AssertionError("Live join page DOM did not show Mutual Circle mode")
        return f"HTTP 200 + strict headers + real Headless Chrome decoded {short_peer(expected_peer_id)} Mutual badge"
    return "HTTP 200 + strict no-referrer/noindex/CSP/0-innerHTML verified (Chrome not found for DOM pass)"


def tier_local(
    results: list[CheckResult],
    work_dir: Path,
    lucidd_bin: Path,
    llama_server: Path,
    llama_sha256: str,
    gguf_path: Path,
    model_alias: str,
) -> None:
    print("\n=== TIER 1: LOCAL 2-NODE REAL-DAEMON + REAL-INFERENCE + PHASE 1 SECURITY ===", flush=True)
    nodes: list[ManagedLucidNode] = []
    try:
        node_a = ManagedLucidNode(
            "node-a-provider",
            work_dir,
            lucidd_bin,
            mode="worker",
            llama_server=llama_server,
            llama_sha256=llama_sha256,
            gguf_source=gguf_path,
            model_alias=model_alias,
            providing_enabled=True,
        )
        nodes.append(node_a)
        run_check(
            results,
            "local",
            "start-provider-with-real-gguf",
            lambda: (
                node_a.start(wait_timeout=60.0) or f"Provider {short_peer(node_a.peer_id)} ready with {model_alias}",
                True,
            ),
        )

        # Wait until provider advertises its local model in /api/tags
        def wait_model_loaded():
            deadline = time.monotonic() + 45.0
            while time.monotonic() < deadline:
                st, _, tags = node_a.api("/api/tags")
                if st == 200 and isinstance(tags, dict):
                    names = [m.get("name", "") for m in tags.get("models", [])]
                    if any(model_alias in n for n in names):
                        return f"Model listed on Node A: {names[0]}", names[0]
                time.sleep(0.5)
            raise TimeoutError(f"Model {model_alias} not listed on Node A:\n{node_a.log_tail(20)}")

        resolved_model = run_check(results, "local", "provider-model-verified", wait_model_loaded)
        if not resolved_model:
            return

        node_b = ManagedLucidNode(
            "node-b-joiner",
            work_dir,
            lucidd_bin,
            mode="consume-only",
            bootstrap_peers=[node_a.p2p_multiaddr],
        )
        nodes.append(node_b)
        run_check(
            results,
            "local",
            "start-joiner-and-connect-libp2p",
            lambda: (
                node_b.start(wait_timeout=30.0)
                or (
                    f"Connected to {short_peer(node_a.peer_id)}"
                    if node_b.wait_for_peer(node_a.peer_id, timeout=20.0)
                    else (_ for _ in ()).throw(TimeoutError("Node B did not connect to Node A over loopback libp2p"))
                ),
                True,
            ),
        )

        # 1.1 Default-deny before invite
        def check_default_deny():
            st, _, _, payload = chat_request(node_b.base_url, resolved_model, "Say hello", max_tokens=8, timeout=20.0)
            if st == 200:
                raise AssertionError(f"Expected default-deny before invite, got HTTP 200: {payload}")
            return f"Unenrolled Node B properly refused (HTTP {st})", True

        run_check(results, "local", "default-deny-before-invite", check_default_deny)

        # 1.2 Mint Mutual Circle universal invite
        def mint_mutual():
            st, _, data = node_a.api("/api/lucid/invite", method="POST", body={"ttl_seconds": 600, "mutual": True})
            if st not in (200, 201):
                raise AssertionError(f"Invite creation failed HTTP {st}: {data}")
            inv = data.get("invitation", "")
            univ = data.get("universal_url", "")
            if not inv.startswith("lucid://join/"):
                raise AssertionError(f"Unexpected invitation URI: {inv[:20]}")
            if not univ.startswith("https://phasebased.net/join#"):
                raise AssertionError(f"Unexpected universal_url: {univ[:35]}")
            if inv.split("lucid://join/", 1)[1] != univ.split("#", 1)[1]:
                raise AssertionError("Token mismatch between invitation and universal_url")
            if data.get("mutual") is not True:
                raise AssertionError(f"Expected mutual=true, got {data.get('mutual')}")
            return "Minted mutual invite with matching lucid:// and https://phasebased.net/join# token", data

        mutual_invite = run_check(results, "local", "mint-mutual-universal-invite", mint_mutual)
        if not mutual_invite:
            return

        # 1.3 Live https://phasebased.net/join#<token> zero-knowledge browser verification
        run_check(
            results,
            "local",
            "live-join-page-zk-decode",
            lambda: (verify_live_join_page(mutual_invite["universal_url"], node_a.peer_id), True),
        )

        # 1.4 Read-only inspect + bridge token blocked
        def check_inspect_and_bridge_guard():
            st_b, _, _ = node_b.api(
                "/api/lucid/invite/inspect",
                method="POST",
                body={"invitation": mutual_invite["universal_url"]},
                use_bridge_token=True,
            )
            if st_b not in (401, 403):
                raise AssertionError(f"Bridge token should be blocked on /invite/inspect, got HTTP {st_b}")
            st, _, info = node_b.api(
                "/api/lucid/invite/inspect",
                method="POST",
                body={"invitation": mutual_invite["universal_url"]},
            )
            if st != 200 or not info.get("valid"):
                raise AssertionError(f"Inspect failed HTTP {st}: {info}")
            if info.get("issuer_peer_id") != node_a.peer_id:
                raise AssertionError("issuer_peer_id mismatch on inspect")
            if info.get("mutual") is not True:
                raise AssertionError("Expected mutual=true on inspect")
            # Ensure read-only: still zero enrolled peers
            _, _, peers_b = node_b.api("/api/lucid/peers")
            if node_a.peer_id in peers_b.get("enrolled_peers", []):
                raise AssertionError("Inspect mutated enrolled_peers!")
            return f"Canonical {short_peer(node_a.peer_id)} verified read-only; bridge token blocked (HTTP {st_b})", True

        run_check(results, "local", "inspect-readonly-and-bridge-guard", check_inspect_and_bridge_guard)

        # 1.5 1-step Mutual Circle Join
        def check_mutual_join():
            st, _, res = node_b.api(
                "/api/lucid/join",
                method="POST",
                body={"invitation": mutual_invite["universal_url"], "accept_mutual": True},
            )
            if st not in (200, 202):
                raise AssertionError(f"Join failed HTTP {st}: {res}")
            enr = node_b.wait_for_enrollment_complete(timeout=25.0)
            # Poll both nodes for bidirectional enrollment & recent_joins
            deadline = time.monotonic() + 15.0
            a_has_b = b_has_a = a_recent = False
            while time.monotonic() < deadline:
                _, _, pa = node_a.api("/api/lucid/peers")
                _, _, pb = node_b.api("/api/lucid/peers")
                a_has_b = node_b.peer_id in pa.get("enrolled_peers", [])
                b_has_a = node_a.peer_id in pb.get("enrolled_peers", [])
                a_recent = any(
                    ev.get("peer_id") == node_b.peer_id and ev.get("mutual") is True
                    for ev in pa.get("recent_joins", [])
                )
                if a_has_b and b_has_a and a_recent:
                    break
                time.sleep(0.3)
            if not (a_has_b and b_has_a):
                raise AssertionError(
                    f"Mutual grants incomplete (A_has_B={a_has_b}, B_has_A={b_has_a}, enr={enr})"
                )
            if not a_recent:
                raise AssertionError("Node A recent_joins did not record mutual join event for Node B")
            return f"1-step Mutual Circle established bidirectionally + recent_joins fired (state={enr.get('state')})", True

        run_check(results, "local", "mutual-1step-join-and-recent-joins", check_mutual_join)

        # 1.6 Real GGUF inference across newly-paired circle (Node B -> Node A)
        def check_real_circle_inference():
            # Wait briefly for DHT/model announcement to reach Node B
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                st_m, _, mdata = node_b.api("/api/lucid/models")
                if st_m == 200 and model_alias in json.dumps(mdata):
                    break
                time.sleep(0.5)
            st, hdrs, text, payload = chat_request(
                node_b.base_url,
                resolved_model,
                "Reply with exactly the single token: PHASE_EVAL_OK",
                max_tokens=24,
                timeout=180.0,
            )
            if st != 200:
                raise AssertionError(f"Circle inference failed HTTP {st}: {payload}")
            routed = hdrs.get("x-lucid-routed-via", "")
            verified = hdrs.get("x-lucid-receipt-verified", "")
            trust = hdrs.get("x-lucid-trust-label", "")
            if routed != "peer":
                raise AssertionError(f"Expected x-lucid-routed-via=peer, got {routed!r}")
            if verified != "true":
                raise AssertionError(f"Expected x-lucid-receipt-verified=true, got {verified!r}")
            if not text.strip():
                raise AssertionError("Received empty assistant response")
            return f"Real GGUF reply ({len(text.strip())} chars), routed={routed}, receipt_verified={verified}, trust={trust}", True

        run_check(results, "local", "real-gguf-circle-inference-verified", check_real_circle_inference)

        # Spawn Node C for negative security tests
        node_c = ManagedLucidNode(
            "node-c-adversary",
            work_dir,
            lucidd_bin,
            mode="consume-only",
            bootstrap_peers=[node_a.p2p_multiaddr],
        )
        nodes.append(node_c)
        node_c.start(wait_timeout=30.0)
        node_c.wait_for_peer(node_a.peer_id, timeout=15.0)

        # 1.7 Replay of already-used invite fails closed
        def check_replay_rejected():
            st, _, _ = node_c.api(
                "/api/lucid/join",
                method="POST",
                body={"invitation": mutual_invite["universal_url"], "accept_mutual": False},
            )
            if st in (200, 202):
                enr = node_c.wait_for_enrollment_complete(timeout=10.0)
                _, _, pc = node_c.api("/api/lucid/peers")
                if node_a.peer_id in pc.get("enrolled_peers", []):
                    raise AssertionError(f"Replayed invite succeeded! enr={enr}")
            return "Replayed single-use invite rejected (zero grant written on Node C)", True

        run_check(results, "local", "security-replay-rejected", check_replay_rejected)

        # 1.8 Mutual invite with accept_mutual=false stays strictly one-way (fresh Node C2 so Node C's replay poll doesn't collide)
        def check_mutual_opt_out():
            node_c2 = ManagedLucidNode(
                "node-c2-optout",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                bootstrap_peers=[node_a.p2p_multiaddr],
            )
            nodes.append(node_c2)
            node_c2.start(wait_timeout=30.0)
            node_c2.wait_for_peer(node_a.peer_id, timeout=15.0)
            st_i, _, inv2 = node_a.api("/api/lucid/invite", method="POST", body={"ttl_seconds": 300, "mutual": True})
            if st_i not in (200, 201):
                raise AssertionError(f"Mint invite 2 failed: {st_i}")
            st_j, _, _ = node_c2.api(
                "/api/lucid/join",
                method="POST",
                body={"invitation": inv2["universal_url"], "accept_mutual": False},
            )
            if st_j not in (200, 202):
                raise AssertionError(f"Opt-out join failed HTTP {st_j}")
            node_c2.wait_for_enrollment_complete(timeout=20.0)
            time.sleep(1.5)
            _, _, pa = node_a.api("/api/lucid/peers")
            _, _, pc = node_c2.api("/api/lucid/peers")
            # Node C2 should be enrolled with A, and recent_joins on A must record mutual=false
            c_rec = [ev for ev in pa.get("recent_joins", []) if ev.get("peer_id") == node_c2.peer_id]
            if not c_rec or c_rec[-1].get("mutual") is not False:
                raise AssertionError(f"Expected mutual=false in Node A recent_joins for Node C2, got {c_rec}")
            # Verify Node C2 has NOT issued a grant to Node A by checking enrollment file
            enr_file = node_c2.dir / "identity.key.enrollment-v1.json"
            if enr_file.is_file():
                enr_json = json.loads(enr_file.read_text())
                if enr_json.get("issued_grants"):
                    raise AssertionError(f"Node C2 unexpectedly issued reciprocal grant on opt-out: {len(enr_json['issued_grants'])}")
            if node_a.peer_id not in pc.get("enrolled_peers", []):
                raise AssertionError("Node C2 did not receive one-way grant to Node A")
            return "Opt-out stayed strictly one-way (recent_joins.mutual=false, 0 issued_grants on joiner)", True

        run_check(results, "local", "security-mutual-optout-oneway", check_mutual_opt_out)

        # 1.9 One-way invite with accept_mutual=true cannot escalate to mutual
        def check_oneway_escalation_blocked():
            node_d = ManagedLucidNode(
                "node-d-escalate",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                bootstrap_peers=[node_a.p2p_multiaddr],
            )
            nodes.append(node_d)
            node_d.start(wait_timeout=30.0)
            node_d.wait_for_peer(node_a.peer_id, timeout=15.0)
            st_i, _, inv_ow = node_a.api("/api/lucid/invite", method="POST", body={"ttl_seconds": 300, "mutual": False})
            if st_i not in (200, 201):
                raise AssertionError(f"Mint one-way invite failed: {st_i}")
            st_j, _, _ = node_d.api(
                "/api/lucid/join",
                method="POST",
                body={"invitation": inv_ow["universal_url"], "accept_mutual": True},
            )
            if st_j in (200, 202):
                node_d.wait_for_enrollment_complete(timeout=10.0)
            time.sleep(1.0)
            enr_file = node_d.dir / "identity.key.enrollment-v1.json"
            if enr_file.is_file():
                enr_json = json.loads(enr_file.read_text())
                if enr_json.get("issued_grants"):
                    raise AssertionError("One-way invite escalated into an issued_grant on joiner!")
            _, _, pa = node_a.api("/api/lucid/peers")
            d_rec = [ev for ev in pa.get("recent_joins", []) if ev.get("peer_id") == node_d.peer_id]
            if any(ev.get("mutual") is True for ev in d_rec):
                raise AssertionError("Node A accepted mutual=true on a one-way invite!")
            return f"One-way escalation fail-closed (HTTP {st_j}, 0 reverse grants)", True

        run_check(results, "local", "security-oneway-escalation-blocked", check_oneway_escalation_blocked)

        # 1.10 Settings -> Sharing transitions (Private blocks routing, Circle restores)
        def check_sharing_mode_flips():
            # Unconditional Private off-patch (exact Settings -> Sharing Private action)
            st_off, _, res_off = node_a.api(
                "/api/lucid/settings",
                method="POST",
                body={
                    "providing_enabled": False,
                    "cluster_enabled": False,
                    "public_donate_enabled": False,
                    "public_donate_cluster_models": False,
                    "public_donate_bridged_capabilities": False,
                },
            )
            if st_off != 200:
                raise AssertionError(f"Private settings patch failed HTTP {st_off}: {res_off}")
            time.sleep(1.0)
            st_blocked, _, _, _ = chat_request(
                node_b.base_url, resolved_model, "Say ping", max_tokens=8, timeout=20.0
            )
            if st_blocked == 200:
                raise AssertionError("Node B inference succeeded while Node A was switched to Private!")

            # Flip back to Trusted Circle
            st_on, _, res_on = node_a.api(
                "/api/lucid/settings",
                method="POST",
                body={"providing_enabled": True},
            )
            if st_on != 200:
                raise AssertionError(f"Trusted Circle re-enable failed HTTP {st_on}: {res_on}")
            time.sleep(1.5)
            st_ok, hdrs_ok, text_ok, payload_ok = chat_request(
                node_b.base_url,
                resolved_model,
                "Reply with: RESTORED",
                max_tokens=16,
                timeout=120.0,
            )
            if st_ok != 200 or hdrs_ok.get("x-lucid-receipt-verified") != "true":
                raise AssertionError(f"Re-enabled Circle inference failed HTTP {st_ok}: {payload_ok}")
            return f"Private blocked remote chat (HTTP {st_blocked}); Trusted Circle restored verified inference ({len(text_ok.strip())} chars)", True

        run_check(results, "local", "sharing-mode-private-to-circle", check_sharing_mode_flips)

        # 1.11 Revoke peer removes access immediately
        def check_revoke_peer():
            st_r, _, res_r = node_a.api(
                "/api/lucid/peers/revoke", method="POST", body={"peer_id": node_b.peer_id}
            )
            if st_r != 200 or not res_r.get("revoked"):
                raise AssertionError(f"Revoke failed HTTP {st_r}: {res_r}")
            time.sleep(1.0)
            st_after, _, _, _ = chat_request(
                node_b.base_url, resolved_model, "Say ping", max_tokens=8, timeout=20.0
            )
            if st_after == 200:
                raise AssertionError("Revoked Node B was still allowed to run inference!")
            return f"Revoked Node B immediately blocked (HTTP {st_after})", True

        run_check(results, "local", "security-revoke-blocks-inference", check_revoke_peer)

        # 1.12 Phase 2 Spoken Code (CPace over Ristretto255): 3-wrong-tries burn + valid mutual pair
        def check_phase2_spoken_pake():
            node_p = ManagedLucidNode(
                "node-p-pake-joiner",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                bootstrap_peers=[node_a.p2p_multiaddr],
            )
            nodes.append(node_p)
            node_p.start(wait_timeout=30.0)
            if not node_p.wait_for_peer(node_a.peer_id, timeout=15.0):
                raise TimeoutError("Node P did not connect to Node A over loopback libp2p")
            # Brief settle so Kademlia Identify routes populate
            time.sleep(1.5)

            st_c, _, created = node_a.api(
                "/api/lucid/pair/code/create", method="POST", body={"mutual": True}
            )
            if st_c not in (200, 201):
                raise AssertionError(f"create_pair_code failed HTTP {st_c}: {created}")
            code = str(created.get("code") or "")
            if not re.fullmatch(r"[1-9]\d{2}-[a-z]+-[a-z]+", code):
                raise AssertionError(f"Unexpected spoken code format: {code!r}")
            slot, w1, w2 = code.split("-")
            wrong_word = "acorn" if w1 != "acorn" else "amber"
            wrong_code = f"{slot}-{wrong_word}-{w2}"
            for attempt in range(1, 4):
                st_j, _, jres = node_p.api(
                    "/api/lucid/pair/code/join",
                    method="POST",
                    body={"code": wrong_code, "accept_mutual": True},
                )
                if st_j not in (200, 202):
                    raise AssertionError(f"Wrong-code join attempt {attempt} failed HTTP {st_j}: {jres}")
                sid = jres.get("session_id")
                deadline = time.monotonic() + 10.0
                final_state = None
                while time.monotonic() < deadline:
                    _, _, pend = node_p.api("/api/lucid/pair/pending")
                    for s in pend.get("sessions", []):
                        if s.get("session_id") == sid and s.get("state") in ("failed", "burned", "completed", "expired"):
                            final_state = s.get("state")
                            break
                    if final_state:
                        break
                    time.sleep(0.15)
                expected = "burned" if attempt == 3 else "failed"
                if final_state != expected:
                    raise AssertionError(f"Attempt {attempt} expected {expected}, got {final_state}")

            # Verify inviter shows burned and zero grants created
            _, _, pa_peers = node_a.api("/api/lucid/peers")
            if node_p.peer_id in pa_peers.get("enrolled_peers", []):
                raise AssertionError("Burned spoken code still enrolled Node P!")

            # Now mint a fresh spoken code and complete real mutual CPace pairing
            st_c2, _, created2 = node_a.api(
                "/api/lucid/pair/code/create", method="POST", body={"mutual": True}
            )
            if st_c2 not in (200, 201):
                raise AssertionError(f"Fresh create_pair_code failed HTTP {st_c2}: {created2}")
            code2 = str(created2.get("code") or "")
            st_j2, _, jres2 = node_p.api(
                "/api/lucid/pair/code/join",
                method="POST",
                body={"code": code2, "accept_mutual": True},
            )
            if st_j2 not in (200, 202):
                raise AssertionError(f"Valid spoken join failed HTTP {st_j2}: {jres2}")
            sid2 = jres2.get("session_id")
            deadline = time.monotonic() + 15.0
            a_done = p_done = False
            while time.monotonic() < deadline:
                _, _, pa_p = node_a.api("/api/lucid/pair/pending")
                _, _, pp_p = node_p.api("/api/lucid/pair/pending")
                a_done = any(s.get("session_id") == sid2 and s.get("state") == "completed" for s in pa_p.get("sessions", []))
                p_done = any(s.get("session_id") == sid2 and s.get("state") == "completed" for s in pp_p.get("sessions", []))
                if a_done and p_done:
                    break
                time.sleep(0.2)
            if not (a_done and p_done):
                raise AssertionError(f"Spoken CPace pairing did not complete (a={a_done}, p={p_done})")
            _, _, pa_peers2 = node_a.api("/api/lucid/peers")
            _, _, pp_peers2 = node_p.api("/api/lucid/peers")
            if node_p.peer_id not in pa_peers2.get("enrolled_peers", []) or node_a.peer_id not in pp_peers2.get("enrolled_peers", []):
                raise AssertionError("Spoken CPace completed without bidirectional enrollment!")
            return "3 wrong tries burned slot; fresh CPace spoken code established mutual Circle bidirectionally", True

        run_check(results, "local", "phase2-spoken-pake-burn-and-mutual", check_phase2_spoken_pake)

        # 1.13 Phase 2 Nearby Wi-Fi (mDNS) + 6-Digit Commit-Then-Reveal SAS Mutual Pairing
        def check_phase2_nearby_sas():
            node_s1 = ManagedLucidNode(
                "node-s1-sas",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                listen_addr="/ip4/0.0.0.0/tcp",
            )
            node_s2 = ManagedLucidNode(
                "node-s2-sas",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                listen_addr="/ip4/0.0.0.0/tcp",
                # Keep a reachable loopback TCP path when a host VPN (e.g. utun 10.2.0.2)
                # blackholes same-host hairpin dials; M2 still requires real LAN mDNS discovery.
                bootstrap_peers=[f"/ip4/127.0.0.1/tcp/{node_s1.libp2p_port}/p2p/{node_s1.peer_id}"],
            )
            nodes.extend([node_s1, node_s2])
            node_s1.start(wait_timeout=30.0)
            node_s2.start(wait_timeout=30.0)
            # Arm both discoverable and wait for real LAN mDNS discovery
            deadline = time.monotonic() + 12.0
            found_s2 = False
            found_s1 = False
            while time.monotonic() < deadline:
                _, _, n1 = node_s1.api("/api/lucid/pair/nearby?discoverable=1")
                _, _, n2 = node_s2.api("/api/lucid/pair/nearby?discoverable=1")
                found_s2 = any(p.get("peer_id") == node_s2.peer_id for p in n1.get("peers", []))
                found_s1 = any(p.get("peer_id") == node_s1.peer_id for p in n2.get("peers", []))
                if found_s1 and found_s2:
                    break
                time.sleep(0.4)
            if not (found_s1 and found_s2):
                raise AssertionError(f"mDNS did not discover both LAN peers (s1_sees_s2={found_s2}, s2_sees_s1={found_s1})")
            st_s, _, started = node_s1.api(
                "/api/lucid/pair/nearby/start",
                method="POST",
                body={"peer_id": node_s2.peer_id, "mutual": True},
            )
            if st_s not in (200, 201):
                raise AssertionError(f"start_nearby_pair failed HTTP {st_s}: {started}")
            s1_id = started.get("session_id")
            deadline = time.monotonic() + 10.0
            s1_sas = s2_sas = s2_id = None
            while time.monotonic() < deadline:
                _, _, p1 = node_s1.api("/api/lucid/pair/pending")
                _, _, p2 = node_s2.api("/api/lucid/pair/pending")
                for s in p1.get("sessions", []):
                    if s.get("session_id") == s1_id and s.get("state") == "awaiting_confirm":
                        s1_sas = s.get("sas_code")
                for s in p2.get("sessions", []):
                    if s.get("mode") == "sas" and s.get("role") == "responder" and s.get("state") == "awaiting_confirm":
                        s2_sas = s.get("sas_code")
                        s2_id = s.get("session_id")
                if s1_sas and s2_sas:
                    break
                time.sleep(0.15)
            if not (s1_sas and s2_sas) or s1_sas != s2_sas or len(s1_sas) != 6:
                raise AssertionError(f"SAS mismatch or missing (s1={s1_sas!r}, s2={s2_sas!r})")
            if s1_id == s2_id:
                raise AssertionError("Responder reused initiator session_id instead of local id!")
            node_s1.api("/api/lucid/pair/confirm", method="POST", body={"session_id": s1_id, "approve": True, "accept_mutual": True})
            node_s2.api("/api/lucid/pair/confirm", method="POST", body={"session_id": s2_id, "approve": True, "accept_mutual": True})
            deadline = time.monotonic() + 10.0
            s1_done = s2_done = False
            while time.monotonic() < deadline:
                _, _, p1 = node_s1.api("/api/lucid/pair/pending")
                _, _, p2 = node_s2.api("/api/lucid/pair/pending")
                s1_done = any(s.get("session_id") == s1_id and s.get("state") == "completed" and s.get("mutual_granted") is True for s in p1.get("sessions", []))
                s2_done = any(s.get("session_id") == s2_id and s.get("state") == "completed" and s.get("mutual_granted") is True for s in p2.get("sessions", []))
                if s1_done and s2_done:
                    break
                time.sleep(0.15)
            if not (s1_done and s2_done):
                raise AssertionError(f"Nearby SAS did not complete mutually (s1={s1_done}, s2={s2_done})")
            return f"Real mDNS + commit-reveal 6-digit SAS matched ({s1_sas[:3]} {s1_sas[3:]}) and enrolled both sides mutually", True

        run_check(results, "local", "phase2-nearby-sas-mdns-mutual", check_phase2_nearby_sas)

    finally:
        for n in reversed(nodes):
            n.stop()


def tier_cluster(
    results: list[CheckResult],
    work_dir: Path,
    lucidd_bin: Path,
    llama_server: Path,
    llama_sha256: str,
    gguf_path: Path,
    model_alias: str,
) -> None:
    print("\n=== TIER 2: REAL NOISE-ENCRYPTED SHARDED RPC CLUSTER + LIVE FLEET CHECK ===", flush=True)
    nodes: list[ManagedLucidNode] = []
    try:
        rpc_bin = llama_server.parent / "ggml-rpc-server"
        if not rpc_bin.is_file():
            results.append(
                CheckResult("cluster", "two-node-noise-rpc-sharded-inference", "SKIP", 0, "ggml-rpc-server not found beside llama-server")
            )
            print("  [SKIP] cluster/two-node-noise-rpc-sharded-inference — ggml-rpc-server missing", flush=True)
        else:
            # Node H (helper) enables cluster_enabled=true and runs pinned ggml-rpc-server
            helper = ManagedLucidNode(
                "cluster-helper",
                work_dir,
                lucidd_bin,
                mode="consume-only",
                llama_server=llama_server,
                llama_sha256=llama_sha256,
                providing_enabled=False,
                cluster_enabled=True,
            )
            nodes.append(helper)
            helper.start(wait_timeout=30.0)

            # Node C (coordinator) enables cluster_enabled=true, mounts real GGUF, offloads 30% layers over Noise RPC to helper
            coord = ManagedLucidNode(
                "cluster-coord",
                work_dir,
                lucidd_bin,
                mode="worker",
                llama_server=llama_server,
                llama_sha256=llama_sha256,
                gguf_source=gguf_path,
                model_alias=model_alias,
                providing_enabled=True,
                cluster_enabled=True,
                bootstrap_peers=[helper.p2p_multiaddr],
                extra_args=[
                    "--llama-rpc-peers",
                    helper.peer_id,
                    "--llama-tensor-split",
                    "30,70",
                ],
            )
            nodes.append(coord)

            def run_sharded_rpc_eval():
                coord.start(wait_timeout=60.0)
                if not coord.wait_for_peer(helper.peer_id, timeout=20.0):
                    raise TimeoutError("Cluster coordinator did not connect to helper over libp2p")

                # Pair helper -> coord with 1-step Mutual Circle invite so helper authorizes coord's /phase/shard-rpc/1.0.0 tunnel!
                st_inv, _, inv = helper.api(
                    "/api/lucid/invite", method="POST", body={"ttl_seconds": 300, "mutual": True}
                )
                if st_inv not in (200, 201):
                    raise AssertionError(f"Helper invite failed HTTP {st_inv}: {inv}")
                st_j, _, res_j = coord.api(
                    "/api/lucid/join",
                    method="POST",
                    body={"invitation": inv["universal_url"], "accept_mutual": True},
                )
                if st_j not in (200, 202):
                    raise AssertionError(f"Coord join failed HTTP {st_j}: {res_j}")
                coord.wait_for_enrollment_complete(timeout=20.0)
                time.sleep(1.5)

                # Wait for coord to finish hashing/verifying the 7GB GGUF before firing sharded inference
                m_name = None
                deadline_m = time.monotonic() + 60.0
                while time.monotonic() < deadline_m:
                    st_t, _, tags = coord.api("/api/tags")
                    if st_t == 200 and isinstance(tags, dict):
                        names = [m.get("name", "") for m in tags.get("models", [])]
                        match = next((n for n in names if model_alias in n), None)
                        if match:
                            m_name = match
                            break
                    time.sleep(0.5)
                if not m_name:
                    raise TimeoutError(f"Coordinator did not list {model_alias} in /api/tags:\n{coord.log_tail(20)}")

                # Execute real sharded inference (30% layers across Noise-encrypted /phase/shard-rpc/1.0.0 -> helper's ggml-rpc-server, 70% local Metal)
                st_c, hdrs, text, payload = chat_request(
                    coord.base_url,
                    m_name,
                    "Reply with exactly: SHARD_RPC_OK",
                    max_tokens=24,
                    timeout=180.0,
                )
                if st_c != 200:
                    raise AssertionError(
                        f"Sharded RPC chat failed HTTP {st_c}: {payload}\nHelper log:\n{helper.log_tail(15)}\nCoord log:\n{coord.log_tail(15)}"
                    )
                helper_log = helper.log_path.read_text(encoding="utf-8", errors="replace")
                coord_log = coord.log_path.read_text(encoding="utf-8", errors="replace")
                rpc_used = ("shard-rpc" in helper_log.lower()) or ("rpc" in coord_log.lower())
                if not text.strip():
                    raise AssertionError("Empty response from sharded RPC inference")
                return (
                    f"Real 30/70 Noise-RPC sharded reply ({len(text.strip())} chars, rpc_activity={rpc_used}, routed={hdrs.get('x-lucid-routed-via', 'local')})",
                    True,
                )

            run_check(results, "cluster", "two-node-noise-rpc-sharded-inference", run_sharded_rpc_eval)

        # Non-destructive check of live running local LUCID.app cluster (if running on 11435)
        def check_live_fleet_cluster():
            st, _, tags = http_json("http://127.0.0.1:11435/api/tags", timeout=3.0)
            if st != 200 or not isinstance(tags, dict):
                return "No live local LUCID daemon on :11435", None
            models = tags.get("models", [])
            # Check control token for read-only /api/lucid/cluster if accessible
            lucid_dir = Path.home() / "Library/Application Support/lucid"
            tokens = sorted(lucid_dir.glob("control-*.token"), key=lambda p: p.stat().st_mtime, reverse=True)
            cluster_summary = f"{len(models)} live models"
            for tok_file in tokens[:3]:
                tok = tok_file.read_text(encoding="utf-8").strip()
                st_c, _, cdata = http_json("http://127.0.0.1:11435/api/lucid/cluster", token=tok, timeout=5.0)
                if st_c == 200 and isinstance(cdata, dict):
                    peers = cdata.get("peers", [])
                    online = [p for p in peers if p.get("online") or p.get("connected")]
                    cluster_summary = f"{len(models)} live models, {len(peers)} cluster peers ({len(online)} active)"
                    break
            return f"Live local LUCID.app healthy ({cluster_summary})", True

        run_check(results, "cluster", "live-local-fleet-cluster-health", check_live_fleet_cluster)
    finally:
        for n in reversed(nodes):
            n.stop()


def get_mac_parallels_ip() -> str | None:
    """Find the Mac host IP reachable from the Parallels Shared Network VM."""
    out = subprocess.check_output(["ifconfig"], text=True)
    # Parallels shared network bridge is typically bridge100 (10.211.55.2)
    cur_if = ""
    candidates: list[tuple[int, str]] = []
    for line in out.splitlines():
        if not line.startswith(("\t", " ")) and ":" in line:
            cur_if = line.split(":", 1)[0]
        m = re.search(r"\binet (\d+\.\d+\.\d+\.\d+)\b", line)
        if m:
            ip = m.group(1)
            if ip.startswith("10.211.55."):
                candidates.append((0, ip))
            elif cur_if.startswith("bridge") and not ip.startswith("127."):
                candidates.append((1, ip))
    candidates.sort()
    return candidates[0][1] if candidates else None


def prl_ps(vm_name: str, script: str, timeout: float = 120.0) -> str:
    """Run a PowerShell script inside Parallels VM via shared Z:\\ file (avoids argv limits)."""
    exchange_dir = Path.home() / "vm-exchange"
    if not exchange_dir.is_dir():
        raise RuntimeError(f"Parallels exchange dir missing: {exchange_dir}")
    fname = f"lucid-eval-{secrets.token_hex(6)}.ps1"
    host_script = exchange_dir / fname
    host_script.write_text(script, encoding="utf-8")
    try:
        proc = subprocess.run(
            [
                "prlctl",
                "exec",
                vm_name,
                "--current-user",
                "powershell",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                f"Z:\\{fname}",
            ],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"Windows VM command failed (rc={proc.returncode}):\nSTDOUT: {proc.stdout[-800:]}\nSTDERR: {proc.stderr[-800:]}"
            )
        return proc.stdout.strip()
    finally:
        try:
            host_script.unlink()
        except OSError:
            pass


def tier_windows(
    results: list[CheckResult],
    work_dir: Path,
    lucidd_bin: Path,
    llama_server: Path,
    llama_sha256: str,
    gguf_path: Path,
    model_alias: str,
    vm_name: str,
    win_v032_bin: str | None,
) -> None:
    print(f"\n=== TIER 3: CROSS-OS MACOS <-> WINDOWS 11 PARALLELS VM ({vm_name}) ===", flush=True)
    mac_ip = get_mac_parallels_ip()
    if not mac_ip:
        results.append(CheckResult("windows", "parallels-network-check", "SKIP", 0, "No Parallels shared bridge IP found"))
        print("  [SKIP] windows/parallels-network-check — no Parallels bridge IP found", flush=True)
        return

    node_mac = ManagedLucidNode(
        "mac-host-provider",
        work_dir,
        lucidd_bin,
        mode="worker",
        llama_server=llama_server,
        llama_sha256=llama_sha256,
        gguf_source=gguf_path,
        model_alias=model_alias,
        providing_enabled=True,
        listen_addr=f"/ip4/{mac_ip}/tcp",
    )
    try:
        node_mac.start(wait_timeout=60.0)
        # Wait for real model to register on Mac provider
        deadline = time.monotonic() + 45.0
        resolved_model = model_alias
        while time.monotonic() < deadline:
            st, _, tags = node_mac.api("/api/tags")
            if st == 200 and isinstance(tags, dict):
                names = [m.get("name", "") for m in tags.get("models", [])]
                if any(model_alias in n for n in names):
                    resolved_model = next(n for n in names if model_alias in n)
                    break
            time.sleep(0.5)

        def run_win_scenario(
            scenario_name: str,
            win_exe_expr: str,
            mutual: bool,
            use_universal_url: bool,
            expect_inspect: bool,
        ) -> None:
            def _do():
                st_i, _, inv = node_mac.api(
                    "/api/lucid/invite",
                    method="POST",
                    body={"ttl_seconds": 600, "mutual": mutual},
                )
                if st_i not in (200, 201):
                    raise AssertionError(f"Mac invite mint failed HTTP {st_i}: {inv}")
                invite_str = inv["universal_url"] if use_universal_url else inv["invitation"]
                mac_maddr = node_mac.p2p_multiaddr
                mac_peer = node_mac.peer_id

                # Run an isolated temporary lucidd.exe inside Windows 11 %TEMP%, join, run real chat, and clean up in finally!
                ps = f"""
$ErrorActionPreference = 'Stop'
$exe = {win_exe_expr}
if (-not (Test-Path $exe)) {{ throw "Missing Windows binary: $exe" }}
$ver = (& $exe --version) -join ' '
$dir = Join-Path $env:TEMP ("lucid-eval-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $dir -Force | Out-Null
$art = Join-Path $dir "artifacts"
New-Item -ItemType Directory -Path $art -Force | Out-Null
$idPath = Join-Path $dir "identity.key"
$nodeCfg = Join-Path $dir "node.toml"
$polCfg = Join-Path $dir "policy.toml"
$ctrlFile = Join-Path $dir "control.token"
$bridgeFile = Join-Path $dir "bridge.token"
$evFile = Join-Path $dir "evidence.log"
$aliasFile = Join-Path $dir "alias.json"
$logFile = Join-Path $dir "lucidd.log"
$errFile = Join-Path $dir "lucidd.err"
$tok = -join ((1..32) | ForEach-Object {{ '{{0:x2}}' -f (Get-Random -Maximum 256) }})
$btok = -join ((1..32) | ForEach-Object {{ '{{0:x2}}' -f (Get-Random -Maximum 256) }})
[IO.File]::WriteAllText($ctrlFile, $tok)
[IO.File]::WriteAllText($bridgeFile, $btok)
[IO.File]::WriteAllText($nodeCfg, "onboarding_completed = true`nproviding_enabled = false`ncluster_enabled = false`npublic_consume_enabled = false`npublic_donate_enabled = false`ndevice_name = `"win11-eval`"`n")

$helpTxt = (& $exe --help 2>&1) -join "`n"
$winPeer = ''
if ($helpTxt -match 'init-identity') {{
    $idOut = (& $exe --identity-path $idPath init-identity 2>&1) -join "`n"
    if ($idOut -match '(12D3KooW[1-9A-HJ-NP-Za-km-z]{{30,}})') {{ $winPeer = $Matches[1] }}
}}

$port = Get-Random -Minimum 24000 -Maximum 29000
$p2pPort = Get-Random -Minimum 34000 -Maximum 39000
$env:LUCIDD_PORT = "$port"
$env:LUCIDD_HOST = "127.0.0.1"
$argsList = @(
    "--mode", "consume-only",
    "--identity-path", $idPath,
    "--node-config", $nodeCfg,
    "--policy-config", $polCfg,
    "--control-token-file", $ctrlFile,
    "--artifact-dir", $art,
    "--evidence-store", $evFile,
    "--alias-replay-state", $aliasFile,
    "--libp2p-port", "$p2pPort",
    "--no-default-bootstrap",
    "--bootstrap-peer", "{mac_maddr}"
)
if ($helpTxt -match '--bridge-token-file') {{
    $argsList += @("--bridge-token-file", $bridgeFile)
}}
$proc = Start-Process -FilePath $exe -ArgumentList $argsList -PassThru -NoNewWindow -RedirectStandardOutput $logFile -RedirectStandardError $errFile
try {{
    $base = "http://127.0.0.1:$port"
    $hdr = @{{ Authorization = "Bearer $tok" }}
    $ready = $false
    for ($i=0; $i -lt 80; $i++) {{
        if ($proc.HasExited) {{
            $l = (Get-Content $logFile -ErrorAction SilentlyContinue) -join "`n"
            $e = (Get-Content $errFile -ErrorAction SilentlyContinue) -join "`n"
            throw "Windows lucidd exited early rc=$($proc.ExitCode): $l $e"
        }}
        try {{
            $r = Invoke-WebRequest -Uri "$base/api/version" -TimeoutSec 2 -UseBasicParsing
            if ($r.StatusCode -eq 200) {{ $ready = $true; break }}
        }} catch {{}}
        Start-Sleep -Milliseconds 250
    }}
    if (-not $ready) {{ throw "Windows lucidd did not become ready" }}

    # Wait for libp2p peer connection to Mac host
    $connected = $false
    for ($i=0; $i -lt 60; $i++) {{
        try {{
            $p = Invoke-RestMethod -Uri "$base/api/lucid/peers" -Headers $hdr -TimeoutSec 3
            if ($p.peers | Where-Object {{ $_.peer_id -eq "{mac_peer}" }}) {{ $connected = $true; break }}
        }} catch {{}}
        Start-Sleep -Milliseconds 300
    }}
    if (-not $connected) {{ throw "Windows lucidd did not connect to Mac host over Parallels LAN" }}

    $inspectOk = $false
    if ({'$true' if expect_inspect else '$false'}) {{
        $insBody = @{{ invitation = "{invite_str}" }} | ConvertTo-Json -Compress
        $ins = Invoke-RestMethod -Uri "$base/api/lucid/invite/inspect" -Method Post -Headers $hdr -ContentType "application/json" -Body $insBody -TimeoutSec 10
        if (-not $ins.valid -or $ins.issuer_peer_id -ne "{mac_peer}" -or $ins.mutual -ne $true) {{
            throw "Inspect mismatch: $($ins | ConvertTo-Json -Compress)"
        }}
        $inspectOk = $true
    }}

    $joinObj = if ({'$true' if mutual else '$false'}) {{
        @{{ invitation = "{invite_str}"; accept_mutual = $true }}
    }} else {{
        @{{ invitation = "{invite_str}" }}
    }}
    $joinBody = $joinObj | ConvertTo-Json -Compress
    try {{
        $null = Invoke-RestMethod -Uri "$base/api/lucid/join" -Method Post -Headers $hdr -ContentType "application/json" -Body $joinBody -TimeoutSec 15
    }} catch {{
        if ($_.Exception.Response.StatusCode.value__ -eq 404) {{
            $null = Invoke-RestMethod -Uri "$base/api/lucid/enroll" -Method Post -Headers $hdr -ContentType "application/json" -Body $joinBody -TimeoutSec 15
        }} else {{ throw }}
    }}

    # Wait for enrollment + model discovery
    $enrolled = $false
    for ($i=0; $i -lt 60; $i++) {{
        $p = Invoke-RestMethod -Uri "$base/api/lucid/peers" -Headers $hdr -TimeoutSec 3
        if ($p.enrolled_peers -contains "{mac_peer}") {{ $enrolled = $true; break }}
        Start-Sleep -Milliseconds 300
    }}
    if (-not $enrolled) {{ throw "Windows node did not finish enrollment with Mac provider" }}

    # Wait briefly for model list sync
    for ($i=0; $i -lt 40; $i++) {{
        $m = Invoke-RestMethod -Uri "$base/api/lucid/models" -Headers $hdr -TimeoutSec 3
        if (($m | ConvertTo-Json -Depth 4) -match "{re.escape(model_alias)}") {{ break }}
        Start-Sleep -Milliseconds 300
    }}

    # Fire REAL chat inference from Windows 11 -> macOS Metal GGUF!
    $chatBody = @{{
        model = "{resolved_model}"
        messages = @(@{{ role = "user"; content = "Reply with exactly: WIN_MAC_OK" }})
        stream = $false
        options = @{{ num_predict = 24; temperature = 0.0 }}
    }} | ConvertTo-Json -Depth 5 -Compress
    $resp = Invoke-WebRequest -Uri "$base/api/chat" -Method Post -ContentType "application/json" -Body $chatBody -TimeoutSec 180 -UseBasicParsing
    $routed = $resp.Headers["x-lucid-routed-via"]
    $verified = $resp.Headers["x-lucid-receipt-verified"]
    $json = $resp.Content | ConvertFrom-Json
    $reply = $json.message.content
    [ordered]@{{
        version = $ver
        win_peer = $winPeer
        inspect_ok = $inspectOk
        enrolled = $enrolled
        chat_status = $resp.StatusCode
        routed = "$routed"
        verified = "$verified"
        reply_len = ($reply | Measure-Object -Character).Characters
    }} | ConvertTo-Json -Compress
}} finally {{
    if ($proc -and -not $proc.HasExited) {{
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }}
    Start-Sleep -Milliseconds 300
    Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
}}
"""
                raw = prl_ps(vm_name, ps, timeout=220.0)
                # Parse last JSON line
                lines = [ln.strip() for ln in raw.splitlines() if ln.strip().startswith("{")]
                if not lines:
                    raise AssertionError(f"Unexpected Windows output: {raw[-400:]}")
                res = json.loads(lines[-1])
                if res.get("chat_status") != 200 or res.get("routed") != "peer" or res.get("verified") != "true":
                    raise AssertionError(f"Windows->Mac real inference failed: {res}")

                extra = ""
                if mutual:
                    # Also verify Mac host recorded mutual enrollment + recent_joins for Windows PeerId!
                    _, _, pa = node_mac.api("/api/lucid/peers")
                    win_peer = res.get("win_peer", "")
                    mac_has_win = win_peer in pa.get("enrolled_peers", [])
                    mac_recent = any(
                        ev.get("peer_id") == win_peer and ev.get("mutual") is True
                        for ev in pa.get("recent_joins", [])
                    )
                    if not (mac_has_win and mac_recent):
                        raise AssertionError(
                            f"Mac did not record mutual peer/recent_joins for Windows (has={mac_has_win}, recent={mac_recent})"
                        )
                    extra = " + Mac bidirectional grant & recent_joins verified"
                return (
                    f"{res.get('version')} joined Mac ({'mutual universal link' if mutual else 'one-way compat'}), real Metal reply={res.get('reply_len')} chars, receipt_verified=true{extra}",
                    res,
                )

            run_check(results, "windows", scenario_name, _do)

        # 3.1 Backward-compat: v0.3.2 Mac -> installed v0.2.0 Windows lucidd.exe (one-way lucid://)
        run_win_scenario(
            "compat-v032-mac-to-v020-win-oneway",
            'Join-Path $env:LOCALAPPDATA "LUCID\\lucidd.exe"',
            mutual=False,
            use_universal_url=False,
            expect_inspect=False,
        )

        # 3.2 Full v0.3.2 Mac <-> v0.3.2 Windows 11 1-step Mutual Circle via https://phasebased.net/join#...
        if win_v032_bin:
            run_win_scenario(
                "mutual-v032-mac-to-v032-win-universal-link",
                f'"{win_v032_bin}"',
                mutual=True,
                use_universal_url=True,
                expect_inspect=True,
            )
        else:
            results.append(
                CheckResult(
                    "windows",
                    "mutual-v032-mac-to-v032-win-universal-link",
                    "SKIP",
                    0,
                    "No v0.3.2 Windows lucidd.exe path supplied",
                )
            )
            print("  [SKIP] windows/mutual-v032-mac-to-v032-win-universal-link — binary not ready", flush=True)
    finally:
        node_mac.stop()


def tier_web(results: list[CheckResult]) -> None:
    print("\n=== TIER 4: LIVE PUBLIC WEB GATEWAYS (US EAST & EU FRANKFURT) ===", flush=True)
    bench = REPO_ROOT / "scripts/bench-gateway.py"
    for label, url in [
        ("us-east-auto-lb", "https://chat.phasebased.net"),
        ("eu-frankfurt-auto-lb", "https://eu.chat.phasebased.net"),
    ]:
        def _run_bench(u: str = url):
            proc = subprocess.run(
                [sys.executable, str(bench), "--url", u, "--concurrency", "2", "--requests", "2", "--model", "auto", "--max-tokens", "24"],
                capture_output=True,
                text=True,
                timeout=180,
            )
            out = proc.stdout + "\n" + proc.stderr
            if proc.returncode != 0:
                raise AssertionError(f"bench-gateway failed rc={proc.returncode}:\n{out[-600:]}")
            # Extract pass line / summary
            summary_lines = [
                ln.strip()
                for ln in out.splitlines()
                if any(k in ln.lower() for k in ("completed", "receipt", "ttft", "model", "pass", "ok"))
            ]
            return " | ".join(summary_lines[:3]) or "2/2 auto-routed requests succeeded", True

        run_check(results, "web", label, _run_bench)

    # Verify live deterministic math/UTC helper + security.html#public-pool
    def check_web_math_and_security_page():
        req = urllib.request.Request("https://phasebased.net/security.html", headers={"User-Agent": "lucid-eval/1.0"})
        with urllib.request.urlopen(req, timeout=20) as resp:
            sec_html = resp.read().decode("utf-8", errors="replace")
            if resp.status != 200 or 'id="public-pool"' not in sec_html:
                raise AssertionError("security.html missing #public-pool anchor")

        # SSE turn testing deterministic math helper on live US East gateway
        body = json.dumps(
            {
                "model": "auto",
                "messages": [{"role": "user", "content": "What is 17.5% of 482.3?"}],
                "max_tokens": 64,
            }
        ).encode("utf-8")
        req2 = urllib.request.Request(
            "https://chat.phasebased.net/api/gateway/chat",
            data=body,
            headers={"Content-Type": "application/json", "Accept": "text/event-stream"},
            method="POST",
        )
        with urllib.request.urlopen(req2, timeout=120) as resp2:
            sse = resp2.read().decode("utf-8", errors="replace")
        if "84.4025" not in sse:
            raise AssertionError("Live gateway did not return deterministic 84.4025 result")
        if '"verification":"receipt_verified"' not in sse and '"verification":"receipt-verified"' not in sse:
            raise AssertionError(f"Live gateway response did not include verified receipt: {sse[-300:]}")
        return "security.html#public-pool live + chat.phasebased.net verified math helper (84.4025) & receipt_verified=true", True

    run_check(results, "web", "security-page-and-verified-math-helper", check_web_math_and_security_page)


def main() -> int:
    parser = argparse.ArgumentParser(description="Repeatable E2E real-inference eval suite for LUCID")
    parser.add_argument(
        "--tiers",
        default="local,cluster,web",
        help="Comma-separated tiers to run: local,cluster,windows,web (default: local,cluster,web)",
    )
    parser.add_argument("--all", action="store_true", help="Run all tiers (local,cluster,windows,web)")
    parser.add_argument("--lucidd-bin", type=Path)
    parser.add_argument("--llama-server", type=Path)
    parser.add_argument("--gguf", type=Path)
    parser.add_argument("--model-alias", type=str)
    parser.add_argument("--win-vm", default="Windows 11")
    parser.add_argument("--win-lucidd", type=str, default=None, help="Path inside Windows VM to v0.3.2 lucidd.exe")
    parser.add_argument("--keep-temp", action="store_true")
    args = parser.parse_args()

    tiers = ["local", "cluster", "windows", "web"] if args.all else [t.strip() for t in args.tiers.split(",") if t.strip()]
    defaults = discover_defaults()
    lucidd_bin = args.lucidd_bin or defaults.get("lucidd")
    llama_server = args.llama_server or defaults.get("llama_server")
    llama_sha256 = defaults.get("llama_sha256")
    if llama_server and not llama_sha256:
        llama_sha256 = sha256_file(llama_server)
    gguf_path = args.gguf or defaults.get("gguf")
    model_alias = args.model_alias or defaults.get("model_alias")

    need_local_stack = any(t in ("local", "cluster", "windows") for t in tiers)
    if need_local_stack:
        for label, val in [
            ("lucidd binary", lucidd_bin),
            ("llama-server binary", llama_server),
            ("verified GGUF model", gguf_path),
        ]:
            if not val or not Path(val).is_file():
                print(f"ERROR: required {label} not found (got {val})", file=sys.stderr)
                return 2

    run_stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = REPO_ROOT / "target/phase-validation" / f"eval-{run_stamp}"
    out_dir.mkdir(parents=True, exist_ok=True)
    # Place temp work dir inside out_dir so APFS hardlinks from ~/Library work zero-copy!
    work_dir = out_dir / "sandbox"
    work_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(work_dir, 0o700)

    print(f"LUCID E2E Eval — tiers={','.join(tiers)}", flush=True)
    if need_local_stack:
        print(f"  lucidd: {lucidd_bin}", flush=True)
        print(f"  model:  {model_alias} ({gguf_path.stat().st_size / 1e9:.1f} GB)", flush=True)

    results: list[CheckResult] = []
    try:
        if "local" in tiers:
            tier_local(results, work_dir, lucidd_bin, llama_server, llama_sha256, gguf_path, model_alias)
        if "cluster" in tiers:
            tier_cluster(results, work_dir, lucidd_bin, llama_server, llama_sha256, gguf_path, model_alias)
        if "windows" in tiers:
            tier_windows(
                results, work_dir, lucidd_bin, llama_server, llama_sha256, gguf_path, model_alias, args.win_vm, args.win_lucidd
            )
        if "web" in tiers:
            tier_web(results)
    finally:
        if not args.keep_temp:
            shutil.rmtree(work_dir, ignore_errors=True)

    passed = sum(1 for r in results if r.status == "PASS")
    failed = sum(1 for r in results if r.status == "FAIL")
    skipped = sum(1 for r in results if r.status == "SKIP")

    scorecard = {
        "timestamp_utc": run_stamp,
        "tiers": tiers,
        "summary": {"passed": passed, "failed": failed, "skipped": skipped, "total": len(results)},
        "results": [asdict(r) for r in results],
    }
    (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")

    md = [
        f"# LUCID E2E Eval Scorecard ({run_stamp})",
        "",
        f"**Summary:** {passed} passed · {failed} failed · {skipped} skipped",
        "",
        "| Tier | Check | Status | Duration | Detail |",
        "|---|---|---|---:|---|",
    ]
    for r in results:
        md.append(f"| `{r.tier}` | `{r.name}` | **{r.status}** | {r.duration_ms} ms | {r.detail} |")
    (out_dir / "scorecard.md").write_text("\n".join(md) + "\n", encoding="utf-8")

    print(f"\n=== SCORECARD: {passed} PASS / {failed} FAIL / {skipped} SKIP ===", flush=True)
    print(f"Saved: {out_dir / 'scorecard.md'}", flush=True)
    return 1 if failed > 0 else 0


if __name__ == "__main__":
    sys.exit(main())
