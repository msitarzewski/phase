#!/usr/bin/env python3
"""Real two-node, one-machine LUCID engine integration test.

Uses ephemeral identities and loopback-only listeners. Never touches installed
LUCID state or user models. This validates network slicing, not cross-host GPU
qualification. Model weights are supplied as read-only inputs.
Runtime/helper and model pins require independently trusted SHA-256 values;
the harness provisions only its own private temporary LUMEN configurations.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request
import urllib.error
import uuid

ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
QWEN_BLOCKS = 32
PIN_INPUTS = ("runtime", "helper", "model", "encoder", "vae")

def pubkey(peer):
    n = 0
    for c in peer:
        n = n * 58 + ALPHABET.index(c)
    data = n.to_bytes((n.bit_length() + 7) // 8, "big")
    data = b"\0" * (len(peer) - len(peer.lstrip("1"))) + data
    assert data[:6] == bytes.fromhex("002408011220") and len(data) == 38
    return data[6:].hex()

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def require_private_dir(path):
    meta = path.lstat()
    if (not stat.S_ISDIR(meta.st_mode) or stat.S_IMODE(meta.st_mode) != 0o700
            or meta.st_uid != os.geteuid()):
        raise ValueError("Expected an owner-private lab directory (0700)")

def private(path, data):
    require_private_dir(path.parent)
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(fd, "w") as f:
        meta = os.fstat(f.fileno())
        if (not stat.S_ISREG(meta.st_mode) or stat.S_IMODE(meta.st_mode) != 0o600
                or meta.st_uid != os.geteuid() or meta.st_nlink != 1):
            raise ValueError("Expected an owner-private single-link lab file (0600)")
        f.write(data)

def verified_pin(path, expected, *, executable=False):
    expected = expected.lower()
    if len(expected) != 64 or any(c not in "0123456789abcdef" for c in expected):
        raise ValueError("Expected an independently trusted SHA-256 digest")
    path = path.absolute()
    if not executable and path.suffix.lower() != ".safetensors":
        raise ValueError("Expected a SafeTensors model component")
    def check(meta):
        if (not stat.S_ISREG(meta.st_mode) or meta.st_uid not in (0, os.geteuid())
                or meta.st_mode & 0o022):
            raise ValueError("Pin must be a trusted-owner regular file without group/other write access")
        if executable and not meta.st_mode & 0o111:
            raise ValueError("Runtime/helper must be executable")
    def fingerprint(meta):
        return (meta.st_dev, meta.st_ino, meta.st_size, meta.st_mtime_ns,
                meta.st_ctime_ns, meta.st_mode, meta.st_uid)
    before = path.lstat()
    check(before)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as file:
        opened = os.fstat(file.fileno())
        check(opened)
        if fingerprint(before) != fingerprint(opened):
            raise ValueError("Pin changed during open")
        digest = hashlib.file_digest(file, "sha256").hexdigest()
        if fingerprint(opened) != fingerprint(os.fstat(file.fileno())):
            raise ValueError("Pin changed while hashing")
    canonical = path.resolve(strict=True)
    if fingerprint(opened) != fingerprint(path.lstat()) or fingerprint(opened) != fingerprint(canonical.lstat()):
        raise ValueError("Pin changed while hashing")
    if digest != expected:
        raise ValueError("Supplied SHA-256 does not match the trusted expected digest")
    if executable and not os.access(canonical, os.X_OK):
        raise ValueError("Runtime/helper is not executable by the lab operator")
    return {"path": str(canonical), "sha256": expected}

def lab_configs(pins, local_budget, helper_budget, device):
    if not (1 <= local_budget <= 256 and 1 <= helper_budget <= 256):
        raise ValueError("Image budgets must be 1–256 GiB")
    if device not in ("MTL0", "CUDA0", "Vulkan0", "ROCm0"):
        raise ValueError("Select a supported single-GPU device")
    return {
        "coordinator": {"runtime": pins["runtime"], "helper": None,
            "max_vram_gib": local_budget, "share_images": False,
            "models": [{"alias": "qwen-smoke", "profile": "qwen-image-2.1-turbo",
                        "weights": pins["model"], "text_encoder": pins["encoder"], "vae": pins["vae"]}]},
        "helper": {"runtime": None, "helper": {"binary": pins["helper"], "device": device},
            "max_vram_gib": helper_budget, "share_images": False, "models": []},
    }

def verify_preprovisioned_status(coordinator, helper, local_budget, helper_budget):
    if (coordinator.get("configured") is not True or coordinator.get("helper_configured") is not False
            or coordinator.get("max_vram_gib") != local_budget or coordinator.get("share_images") is not False
            or coordinator.get("models") != [{"alias": "qwen-smoke", "profile": "qwen-image-2.1-turbo"}]
            or helper.get("configured") is not False or helper.get("helper_configured") is not True
            or helper.get("max_vram_gib") != helper_budget or helper.get("share_images") is not False
            or helper.get("models") != []):
        raise AssertionError("Daemon status does not match the isolated pre-pinned LUMEN configuration")

def wait_for_discovery(fetch, peer, attempts=30, sleep=time.sleep):
    for attempt in range(attempts):
        if any(p.get("peer_id") == peer for p in fetch().get("peers", [])):
            return
        if attempt + 1 < attempts:
            sleep(1)
    raise AssertionError("Coordinator did not discover the configured helper")

def verify_placement(result):
    counts = result.get("block_counts")
    if (result.get("route") != "distributed" or not isinstance(counts, list)
            or len(counts) != 2 or any(type(n) is not int or n <= 0 for n in counts)
            or sum(counts) != QWEN_BLOCKS):
        raise AssertionError("Expected two positive assignments covering all 32 Qwen blocks")

def read_generation(response, revoke=None):
    terminal = None
    revoked = False
    for raw in response:
        ev = json.loads(raw)
        kind = ev["type"]
        print({k: v for k, v in ev.items() if k != "data_url"}, flush=True)
        if terminal is not None:
            raise AssertionError("Event received after terminal generation event")
        if kind == "result":
            if revoke is not None:
                raise AssertionError("Revocation test produced a successful image")
            verify_placement(ev)
            terminal = ev
        elif kind == "error":
            if revoke is None or not revoked:
                raise AssertionError("Generation failed before expected helper revocation")
            terminal = ev
        elif (kind == "progress" and revoke is not None and not revoked
              and ev.get("fraction") is not None and 0 < ev["fraction"] < 1):
            revoke()
            revoked = True
    if terminal is None:
        raise AssertionError("Generation stream ended without a terminal event")
    return terminal

def wait_for_idle(fetch, attempts=20, sleep=time.sleep):
    for attempt in range(attempts):
        statuses = fetch()
        if len(statuses) == 2 and all(
            isinstance(status.get("queue"), dict)
            and type(status["queue"].get("active_slots")) is int
            and status["queue"]["active_slots"] == 0
            and "image_activity" in status and status["image_activity"] is None
            for status in statuses
        ):
            return
        if attempt + 1 < attempts:
            sleep(.5)
    raise AssertionError("Image job did not release both GPU slots and image activity")

def stop_processes(processes):
    """Reap only daemons launched by this harness; report unclean shutdowns."""
    failures = []
    for name, process in reversed(processes):
        try:
            early_exit = process.poll() is not None
            forced = False
            try:
                process.stdin.close()
            except OSError:
                # Still reap the process even if closing its pipe fails.
                forced = True
            try:
                process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                forced = True
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
            status = process.poll()
            if early_exit or forced or status != 0:
                failures.append(f"{name}: unclean shutdown (exit={status}, forced={forced}, early={early_exit})")
            else:
                print(f"{name}: clean shutdown verified (exit=0)", flush=True)
        except Exception as exc:
            failures.append(f"{name}: cleanup failed ({exc})")
    if failures:
        raise AssertionError("; ".join(failures))

def main():
    p = argparse.ArgumentParser(epilog="Use --self-test alone for deterministic checks without launching daemons.")
    for name in ("lucidd", "lumend", "runtime", "helper", "model", "encoder", "vae", "evidence"):
        p.add_argument("--" + name, required=True, type=Path)
    for name in PIN_INPUTS:
        p.add_argument("--" + name + "-sha256", required=True, help="Independently trusted expected SHA-256")
    p.add_argument("--local-budget", type=int, default=14)
    p.add_argument("--helper-budget", type=int, default=12)
    p.add_argument("--size", type=int, default=512)
    p.add_argument("--device", default="MTL0")
    p.add_argument("--skip-loss", action="store_true")
    args = p.parse_args()
    if os.name != "posix":
        p.error("This lab harness requires Unix owner-private file permissions")
    try:
        pins = {name: verified_pin(getattr(args, name), getattr(args, name + "_sha256"),
                                  executable=name in ("runtime", "helper")) for name in PIN_INPUTS}
        configs = lab_configs(pins, args.local_budget, args.helper_budget, args.device)
    except (OSError, ValueError) as exc:
        p.error(str(exc))
    evidence = args.evidence.resolve()
    evidence.mkdir(mode=0o700, parents=True, exist_ok=False)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    processes = []
    with tempfile.TemporaryDirectory(prefix="lumen-engine-", dir=evidence) as root:
        root = Path(root)
        require_private_dir(root)
        nodes = {}
        # Pending: verify refusal of an unenrolled stranger in a separately
        # authorized network test; do not launch an extra service here.
        for name in ("coordinator", "helper"):
            state = root / name
            state.mkdir(mode=0o700)
            private(state / "lumen-config.json", json.dumps(configs[name]))
            peer = subprocess.check_output([str(args.lumend.resolve()), "peer-id", "--state-dir", str(state)], text=True).strip()
            api, network = port(), port()
            token = secrets.token_hex(32)
            private(state / "control.token", token)
            nodes[name] = dict(path=state, peer=peer, pubkey=pubkey(peer), api=api, network=network, token=token)
        def call(node, path, payload=None, auth=True, streaming=False):
            headers = {"Content-Type":"application/json"}
            if auth:
                headers["Authorization"] = "Bearer " + node["token"]
            body = None if payload is None else json.dumps(payload).encode()
            req = urllib.request.Request(f"http://127.0.0.1:{node['api']}{path}", data=body, headers=headers)
            response = opener.open(req, timeout=900 if streaming else 120)
            if streaming:
                return response
            with response:
                return json.load(response)
        def launch(name, trusted, bootstrap=None, helpers=()):
            node = nodes[name]
            state = node["path"]
            private(state / "node.toml", "schema = 1\ncluster_enabled = true\ncluster_rpc_peers = " + json.dumps(list(helpers)) + "\n")
            private(state / "policy.toml", "auto_pause_on_battery = false\nauthorized_submitters = " + json.dumps([nodes[n]["pubkey"] for n in trusted]) + "\n")
            cmd = [str(args.lucidd.resolve()), "--mode", "auto", "--identity-path", str(state/"identity.key"),
                   "--node-config", str(state/"node.toml"), "--policy-config", str(state/"policy.toml"), "--control-token-file", str(state/"control.token"),
                   "--artifact-dir",str(state/"artifacts"), "--no-default-bootstrap", "--no-bootstrap-relays",
                   "--listen-address",f"/ip4/127.0.0.1/tcp/{node['network']}", "--exit-on-stdin-eof"]
            if bootstrap:
                other = nodes[bootstrap]
                cmd += ["--bootstrap-peer", f"/ip4/127.0.0.1/tcp/{other['network']}/p2p/{other['peer']}"]
            env = dict(os.environ, LUCIDD_HOST="127.0.0.1", LUCIDD_PORT=str(node["api"]), RUST_LOG="warn,lucidd=info,phase_net=warn")
            with open(evidence/(name+".log"),"w") as log:
                process = subprocess.Popen(cmd, env=env, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT)
                processes.append((name, process))
            node["process"]=process
            for _ in range(120):
                if process.poll() is not None:
                    raise RuntimeError(f"{name} exited; see log")
                try:
                    call(node,"/api/version")
                    return
                except (OSError,urllib.error.URLError):
                    time.sleep(.25)
            raise RuntimeError("Daemon startup timed out")
        try:
            launch("helper", ["coordinator"])
            launch("coordinator", ["helper"], bootstrap="helper",helpers=[nodes["helper"]["peer"]])
            h,c=nodes["helper"],nodes["coordinator"]
            try:
                call(c,"/api/lucid/images",auth=False)
                raise AssertionError("Unauthenticated control accepted")
            except urllib.error.HTTPError as e:
                assert e.code==401
            verify_preprovisioned_status(call(c,"/api/lucid/images"), call(h,"/api/lucid/images"),
                                         args.local_budget, args.helper_budget)
            if call(h,"/api/lucid/images",{"action":"share","enabled":True}).get("share_images") is not True:
                raise AssertionError("Helper did not accept explicit image-sharing consent")
            wait_for_discovery(lambda: call(c,"/api/lucid/peers"), h["peer"])
            def generate(loss=False):
                payload={"request_id":str(uuid.uuid4()),"model":"qwen-smoke","prompt":"A cobalt glass sculpture in a bright gallery","width":args.size,"height":args.size,"seed":42,"execution":"distributed"}
                def revoke():
                    call(h,"/api/lucid/images",{"action":"share","enabled":False})
                with call(c,"/api/lucid/images/generate",payload,streaming=True) as response:
                    result = read_generation(response, revoke if loss else None)
                if loss:
                    wait_for_idle(lambda: [call(node,"/api/lucid/telemetry") for node in (c,h)])
                    print("Helper revocation prevents a successful image; both GPU slots released",flush=True)
                    return
                import base64
                png=base64.b64decode(result["data_url"].split(",",1)[1])
                if hashlib.sha256(png).hexdigest()!=result["cid"]:
                    raise AssertionError("Distributed PNG SHA-256 does not match CID")
                (evidence/"distributed.png").write_bytes(png)
                (evidence/"result.json").write_text(json.dumps({k:v for k,v in result.items() if k!="data_url"},indent=2))
                wait_for_idle(lambda: [call(node,"/api/lucid/telemetry") for node in (c,h)])
            generate()
            if not args.skip_loss:
                time.sleep(6)
                generate(loss=True)
        finally:
            stop_processes(processes)

def self_test():
    """Deterministic harness checks: no native binaries, sockets or GPU jobs."""
    import unittest
    from unittest.mock import Mock, patch

    class HarnessChecks(unittest.TestCase):
        def test_verified_pin_requires_digest_and_safe_permissions(self):
            with tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                binary = root / "fixture-runtime"
                binary.write_bytes(b"deterministic test fixture")
                binary.chmod(0o700)
                expected = hashlib.sha256(binary.read_bytes()).hexdigest()
                self.assertEqual(verified_pin(binary, expected, executable=True),
                                 {"path": str(binary.resolve()), "sha256": expected})
                with self.assertRaisesRegex(ValueError, "does not match"):
                    verified_pin(binary, "0" * 64, executable=True)
                with self.assertRaisesRegex(ValueError, "trusted SHA-256"):
                    verified_pin(binary, "invalid", executable=True)
                binary.chmod(0o720)
                with self.assertRaisesRegex(ValueError, "group/other write"):
                    verified_pin(binary, expected, executable=True)
                binary.chmod(0o600)
                with self.assertRaisesRegex(ValueError, "executable"):
                    verified_pin(binary, expected, executable=True)
                model = root / "fixture.safetensors"
                model.write_bytes(b"model fixture")
                model.chmod(0o600)
                model_digest = hashlib.sha256(model.read_bytes()).hexdigest()
                self.assertEqual(verified_pin(model, model_digest)["sha256"], model_digest)
                link = root / "linked.safetensors"
                link.symlink_to(model)
                with self.assertRaisesRegex(ValueError, "regular file"):
                    verified_pin(link, model_digest)
                with self.assertRaisesRegex(ValueError, "SafeTensors"):
                    verified_pin(binary, expected)

        def test_config_preprovisions_only_selected_inputs_in_private_state(self):
            with tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                pins = {}
                for name in PIN_INPUTS:
                    executable = name in ("runtime", "helper")
                    path = root / ("fixture-" + name if executable else "fixture-" + name + ".safetensors")
                    content = name.encode()
                    path.write_bytes(content)
                    path.chmod(0o700 if executable else 0o600)
                    pins[name] = verified_pin(path, hashlib.sha256(content).hexdigest(), executable=executable)
                configs = lab_configs(pins, 24, 12, "MTL0")
                self.assertEqual(configs["coordinator"]["runtime"], pins["runtime"])
                self.assertEqual(configs["coordinator"]["models"][0]["weights"], pins["model"])
                self.assertEqual(configs["coordinator"]["models"][0]["text_encoder"], pins["encoder"])
                self.assertEqual(configs["coordinator"]["models"][0]["vae"], pins["vae"])
                self.assertEqual(configs["helper"]["helper"], {"binary": pins["helper"], "device": "MTL0"})
                self.assertIsNone(configs["helper"]["runtime"])
                self.assertFalse(configs["helper"]["share_images"])
                self.assertEqual(configs["helper"]["models"], [])
                for name, config in configs.items():
                    state = root / name
                    state.mkdir(mode=0o700)
                    path = state / "lumen-config.json"
                    private(path, json.dumps(config))
                    meta = path.lstat()
                    self.assertEqual(stat.S_IMODE(meta.st_mode), 0o600)
                    self.assertEqual(meta.st_uid, os.geteuid())
                    self.assertEqual(meta.st_nlink, 1)
                    self.assertEqual(json.loads(path.read_text()), config)
                    with self.assertRaises(FileExistsError):
                        private(path, "must not overwrite")
                    self.assertEqual(json.loads(path.read_text()), config)
                with self.assertRaises(ValueError):
                    lab_configs(pins, 0, 12, "MTL0")

        def test_private_config_refuses_nonprivate_directory(self):
            with tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                root.chmod(0o755)
                path = root / "lumen-config.json"
                with self.assertRaisesRegex(ValueError, "owner-private"):
                    private(path, "{}")
                self.assertFalse(path.exists())

        def test_status_must_match_prepinned_configuration(self):
            coordinator = {"configured": True, "helper_configured": False, "max_vram_gib": 24,
                           "share_images": False, "models": [{"alias": "qwen-smoke", "profile": "qwen-image-2.1-turbo"}]}
            helper = {"configured": False, "helper_configured": True, "max_vram_gib": 12,
                      "share_images": False, "models": []}
            verify_preprovisioned_status(coordinator, helper, 24, 12)
            with self.assertRaises(AssertionError):
                verify_preprovisioned_status(coordinator, {**helper, "share_images": True}, 24, 12)
            with self.assertRaises(AssertionError):
                verify_preprovisioned_status({**coordinator, "models": []}, helper, 24, 12)

        def test_discovery_requires_expected_peer(self):
            fetch = Mock(side_effect=[{"peers": [{"peer_id": "other"}]},
                                      {"peers": [{"peer_id": "helper"}]}])
            pause = Mock()
            wait_for_discovery(fetch, "helper", attempts=2, sleep=pause)
            pause.assert_called_once_with(1)

        def test_discovery_timeout(self):
            fetch = Mock(return_value={"peers": [{"peer_id": "other"}]})
            with self.assertRaisesRegex(AssertionError, "did not discover"):
                wait_for_discovery(fetch, "helper", attempts=2, sleep=Mock())
            self.assertEqual(fetch.call_count, 2)

        def test_exact_distributed_placement(self):
            for counts in ([31, 1], [8, 24]):
                verify_placement({"route": "distributed", "block_counts": counts})
            for counts in ([31, 2], [32, 0], [32], [16, 8, 8], [True, 31], [1.0, 31], None):
                with self.subTest(counts=counts), self.assertRaises(AssertionError):
                    verify_placement({"route": "distributed", "block_counts": counts})
            with self.assertRaises(AssertionError):
                verify_placement({"route": "local", "block_counts": [31, 1]})

        def test_success_requires_terminal_result(self):
            result = {"type": "result", "route": "distributed", "block_counts": [31, 1]}
            with patch("builtins.print"):
                self.assertEqual(read_generation([json.dumps(result)]), result)
            with self.assertRaisesRegex(AssertionError, "without a terminal event"):
                read_generation([])

        def test_revocation_requires_error_and_drains_stream(self):
            progress = {"type": "progress", "fraction": .125}
            error = {"type": "error", "message": "cancelled"}
            revoke = Mock()
            with patch("builtins.print"):
                self.assertEqual(read_generation(map(json.dumps, [progress, error]), revoke), error)
            revoke.assert_called_once_with()

        def test_revocation_rejects_success_even_after_error(self):
            progress = {"type": "progress", "fraction": .125}
            error = {"type": "error"}
            result = {"type": "result", "route": "distributed", "block_counts": [31, 1]}
            for events in ([result], [progress, result], [progress, error, result], [error], [progress]):
                with self.subTest(events=events), patch("builtins.print"), self.assertRaises(AssertionError):
                    read_generation(map(json.dumps, events), Mock())

        def test_idle_requires_both_slots_and_activity(self):
            idle = {"queue": {"active_slots": 0}, "image_activity": None}
            busy = {"queue": {"active_slots": 1}, "image_activity": {"role": "helper"}}
            wait_for_idle(Mock(side_effect=[[idle, busy], [idle, idle]]), attempts=2, sleep=Mock())
            for incomplete in ({}, {"queue": {}}, {"queue": {"active_slots": 0}},
                               {"queue": {"active_slots": 0}, "image_activity": {"role": "helper"}}):
                with self.subTest(status=incomplete), self.assertRaises(AssertionError):
                    wait_for_idle(Mock(return_value=[idle, incomplete]), attempts=1, sleep=Mock())

        def test_clean_shutdown_is_reaped(self):
            process = Mock()
            process.poll.side_effect = [None, 0]
            with patch("builtins.print"):
                stop_processes([("helper", process)])
            process.stdin.close.assert_called_once_with()
            process.wait.assert_called_once_with(timeout=20)
            process.terminate.assert_not_called()

        def test_forced_shutdown_fails_but_reaps_all(self):
            clean = Mock()
            clean.poll.side_effect = [None, 0]
            stuck = Mock()
            stuck.poll.side_effect = [None, -9]
            stuck.wait.side_effect = [subprocess.TimeoutExpired("test", 20),
                                     subprocess.TimeoutExpired("test", 5), -9]
            with patch("builtins.print"), self.assertRaisesRegex(AssertionError, "unclean shutdown"):
                stop_processes([("helper", clean), ("coordinator", stuck)])
            stuck.terminate.assert_called_once_with()
            stuck.kill.assert_called_once_with()
            clean.stdin.close.assert_called_once_with()
            clean.wait.assert_called_once_with(timeout=20)

        def test_premature_exit_is_not_clean_shutdown(self):
            process = Mock()
            process.poll.return_value = 0
            with self.assertRaisesRegex(AssertionError, "early=True"):
                stop_processes([("helper", process)])
            process.wait.assert_called_once_with(timeout=20)

    result = unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(HarnessChecks))
    return 0 if result.wasSuccessful() else 1

if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        sys.exit(self_test())
    main()
