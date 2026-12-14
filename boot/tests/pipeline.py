"""Sign lab artifacts or drive the seed through real CLIs with kexec intercepted."""
from datetime import datetime, timezone
import os
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import subprocess
import sys
import threading

work = Path(sys.argv[1])
key = work / "lab-key.pem"
public = work / "root.pub"
artifacts = {"kernel": b"test kernel", "initramfs": b"test initramfs", "rootfs": b"test rootfs"}
requests = []


def openssl(*args):
    return subprocess.check_output(["openssl", *args])


if not key.exists():
    openssl("genpkey", "-algorithm", "Ed25519", "-out", key)
key.chmod(0o600)
public.write_bytes(openssl("pkey", "-in", key, "-pubout", "-outform", "DER")[-32:])


def sign(payload):
    data = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode()
    digest = work / "digest"
    digest.write_bytes(hashlib.sha256(data).digest())
    sig = openssl("pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", digest)
    return dict(payload, signed={"data": base64.b64encode(data).decode()},
                signatures=[{"keyid": "sha256:" + hashlib.sha256(public.read_bytes()).hexdigest(), "sig": base64.b64encode(sig).decode()}])


def publish(arch, port):
    import jsonschema

    epoch = int(os.environ["SOURCE_DATE_EPOCH"])
    sign_epoch_raw = os.environ.get("SIGN_EPOCH", "").strip()
    sign_epoch = int(sign_epoch_raw) if sign_epoch_raw else epoch
    if sign_epoch < epoch:
        sys.exit("SIGN_EPOCH must not be earlier than SOURCE_DATE_EPOCH")
    if not 1 <= port <= 65535 or arch not in ("x86_64", "arm64"):
        sys.exit("Invalid lab port or architecture")
    directory = work / "provider" / "stable" / arch
    # Default to QEMU user networking's synthetic gateway; override LAB_HOST for LAN USB boots.
    host = os.environ.get("LAB_HOST", "10.0.2.2").strip()
    if not host or any(c.isspace() or c in "/?#" for c in host):
        sys.exit("Invalid LAB_HOST")
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    base = f"http://{host}:{port}/stable/{arch}"
    def utc(ts):
        return datetime.fromtimestamp(ts, timezone.utc).isoformat()
    payload = {"version": "0.1", "manifest_version": sign_epoch, "arch": arch, "channel": "stable",
               "created_at": utc(sign_epoch), "not_before": sign_epoch,
               "expires_at": utc(sign_epoch + 7 * 86400),
               "artifacts": {}}
    for name in ("kernel", "initramfs"):
        path = directory / name
        with path.open("rb") as src:
            digest = hashlib.file_digest(src, "sha256").hexdigest()
        payload["artifacts"][name] = {"hash": "sha256:" + digest, "size": path.stat().st_size,
                                      "urls": [base + "/" + name]}
    envelope = sign(payload)
    schema = Path(__file__).resolve().parents[1] / "schemas/manifest.schema.json"
    validator = jsonschema.Draft202012Validator(json.loads(schema.read_text()))
    if not validator.is_valid(envelope):
        sys.exit("Contract B failed schema validation")
    (directory / "boot.json").write_text(json.dumps(envelope, sort_keys=True) + "\n")
    print("PASS signed Contract B schema", arch)


if len(sys.argv) == 4:
    publish(sys.argv[2], int(sys.argv[3]))
    sys.exit(0)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        requests.append(self.path)
        if self.path == "/redirect.json":
            self.send_response(302)
            self.send_header("Location", "/manifest.json")
            self.end_headers()
            return
        if self.path == "/manifest.json":
            body = json.dumps(self.server.envelope).encode()
        else:
            body = self.server.blobs[self.path[1:]]
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


# Never run a real kexec on a developer host, even if installed.
drive = r"""
. ./boot/initramfs/init
uname() { echo x86_64; }
kexec() { printf '%s\n' "$*" >> "$BOOT_DIR/handoff"; }
parse_cmdline "phase.mode=$1 phase.nowrite=true phase.provider=$2" || exit 2
ROOT_KEY=$3
NOT_BEFORE_FILE=$5
if [ "$6" = clock ]; then date() { echo 1609459200; }; fi
BOOT_DIR=$4
boot_from_provider
"""


def exercise(server, case, expected):
    base = f"http://127.0.0.1:{server.server_port}"
    payload = {"version": "0.1", "manifest_version": 4, "arch": "x86_64", "channel": "stable",
               "not_before": 1735689600, "expires_at": "2099-01-01T00:00:00Z", "artifacts": {}}
    server.blobs = artifacts.copy()
    for name, body in artifacts.items():
        prefix = "" if name == "initramfs" else "sha256:"
        payload["artifacts"][name] = {"hash": prefix + hashlib.sha256(body).hexdigest(),
                                     "size": len(body), "urls": [base + "/" + name]}
    if case == "tampered":
        server.blobs["kernel"] = b"evil kernel"
    elif case == "short":
        payload["artifacts"]["kernel"]["hash"] = "sha256:1234"
    elif case == "expired":
        payload["expires_at"] = "2000-01-01T00:00:00Z"
    elif case == "missing-expiry":
        del payload["expires_at"]
    elif case == "future":
        payload["not_before"] = 4000000000
    elif case == "wrong-arch":
        payload["arch"] = "arm64"
    elif case == "redirect":
        base += "/redirect.json"
    server.envelope = sign(payload)
    if case == "outer":
        server.envelope["artifacts"]["kernel"]["size"] += 1
    if case == "unsigned":
        server.envelope["signatures"] = []

    requests.clear()
    mode = "internet" if case == "plaintext" else "local"
    output = work / case
    floor = work / "not-before"
    floor.write_text("1735689600\n")
    result = subprocess.run(["sh", "-c", drive, "phase-test", mode, base, public, output, floor, case],
                            text=True, capture_output=True, timeout=30)
    log = result.stdout + result.stderr
    # A real kexec never returns. The test double returns after recording -e.
    assert result.returncode == 1 and "panicked" not in log and expected in log, (case, log)
    handoff = output / "handoff"
    if case == "valid":
        assert requests == ["/manifest.json", "/kernel", "/initramfs", "/rootfs"], requests
        for name, body in artifacts.items():
            assert (output / name).read_bytes() == body
            assert (output / (name + ".sha256")).read_text() == hashlib.sha256(body).hexdigest()
        load, execute = handoff.read_text().splitlines()
        assert load.startswith("-l ") and execute == "-e"
        assert "console=ttyS0,115200 phase.mode=local" in load and "phase.nowrite=true phase.cache=false ro" in load
    else:
        assert not handoff.exists() and not (output / "kernel").exists(), case
        assert not list(output.glob("*.tmp")), case
        if case in ("plaintext", "clock"):
            assert not requests, requests
        elif case == "redirect":
            assert requests == ["/redirect.json"]
        elif case != "tampered":
            assert requests == ["/manifest.json"], requests
    print("PASS signed pipeline", case)


with HTTPServer(("127.0.0.1", 0), Provider) as provider:
    thread = threading.Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    try:
        for name, message in [
            ("valid", "VERIFIED"), ("tampered", "Hash mismatch"),
            ("short", "64 hexadecimal digits"), ("outer", "Signed payload mismatch"),
            ("clock", "RTC clock skew"), ("future", "future not_before"),
            ("expired", "Manifest expired"), ("missing-expiry", "Missing expires_at"),
            ("unsigned", "No valid signature"), ("wrong-arch", "Architecture mismatch"),
            ("plaintext", "HTTPS required"), ("redirect", "Manifest HTTP error: 302"),
        ]:
            exercise(provider, name, message)
    finally:
        provider.shutdown()
        thread.join()
