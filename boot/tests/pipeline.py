"""Drive PID 1's fetch_and_boot through real CLIs, intercepting only kexec."""
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import subprocess
import sys
import threading

work = Path(sys.argv[1])
key = work / "test-key.pem"
public = work / "root.pub"
artifacts = {"kernel": b"test kernel", "initramfs": b"test initramfs", "rootfs": b"test rootfs"}
requests = []


def openssl(*args):
    return subprocess.check_output(["openssl", *args])


openssl("genpkey", "-algorithm", "Ed25519", "-out", key)
public.write_bytes(openssl("pkey", "-in", key, "-pubout", "-outform", "DER")[-32:])


def sign(payload):
    data = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode()
    digest = work / "digest"
    digest.write_bytes(hashlib.sha256(data).digest())
    sig = openssl("pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", digest)
    return dict(payload, signed={"data": base64.b64encode(data).decode()},
                signatures=[{"keyid": "test", "sig": base64.b64encode(sig).decode()}])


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
BOOT_DIR=$4
boot_from_provider
"""


def exercise(server, case, expected):
    base = f"http://127.0.0.1:{server.server_port}"
    payload = {"version": "0.1", "manifest_version": 4, "arch": "x86_64", "channel": "stable",
               "expires_at": "2099-01-01T00:00:00Z", "artifacts": {}}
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
    result = subprocess.run(["sh", "-c", drive, "phase-test", mode, base, public, output],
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
        if case == "plaintext":
            assert not requests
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
            ("expired", "Manifest expired"), ("missing-expiry", "Missing expires_at"),
            ("unsigned", "No valid signature"), ("wrong-arch", "Architecture mismatch"),
            ("plaintext", "HTTPS required"), ("redirect", "Manifest HTTP error: 302"),
        ]:
            exercise(provider, name, message)
    finally:
        provider.shutdown()
        thread.join()
