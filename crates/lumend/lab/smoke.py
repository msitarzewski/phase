#!/usr/bin/env python3
"""Run one real image through an isolated, peer-pinned Phase RPC lab.

Both identities share the local host: this qualifies the transport and backend,
not distinct physical GPUs. The caller supplies trusted, matching executables.
"""

import argparse
import hashlib
import json
import select
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lumend", type=Path, required=True)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--model-sha256", required=True)
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--helper-device", default="MTL0")
    parser.add_argument("--placement", default="diffusion={rpc},te=CPU,vae=CPU")
    args = parser.parse_args()

    cli, runtime, helper, model = map(
        Path.resolve, (args.lumend, args.runtime, args.helper, args.model)
    )
    state = args.state_dir.resolve()
    runtime_hash = sha256(runtime)
    lab = Path(tempfile.mkdtemp(prefix="rpc-lab-", dir=state.parent))
    print("Lab logs:", lab, flush=True)

    client_id = subprocess.check_output(
        [cli, "peer-id", "--state-dir", state], text=True
    ).strip()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        rpc_port = sock.getsockname()[1]

    children = []
    logs = []

    def start(command, name, announce=False):
        log = (lab / (name + ".log")).open("w+")
        logs.append(log)
        process = subprocess.Popen(
            [str(arg) for arg in command],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE if announce else log,
            stderr=log,
            text=True,
            bufsize=1,
        )
        children.append((process, name))
        return process

    def ready(process):
        if not select.select([process.stdout], [], [], 20)[0]:
            raise RuntimeError("CLI did not report readiness")
        line = process.stdout.readline()
        if not line:
            raise RuntimeError("CLI exited before readiness")
        return json.loads(line)

    def run(command, name, timeout):
        result = subprocess.run(
            [str(arg) for arg in command],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        (lab / (name + ".log")).write_text(
            result.stdout + "\n--- backend stderr ---\n" + result.stderr
        )
        print(name, "exit", result.returncode, flush=True)
        if result.returncode:
            print((result.stdout + "\n" + result.stderr)[-2400:], flush=True)
        return result

    try:
        server = start([helper, rpc_port, args.helper_device], "helper")
        time.sleep(2)
        if server.poll() is not None:
            raise RuntimeError("matching RPC helper did not start")

        provider = start(
            [
                cli, "rpc-serve", "--state-dir", lab / "provider",
                "--listen", "/ip4/127.0.0.1/tcp/0", "--allow-peer", client_id,
                "--target", f"127.0.0.1:{rpc_port}",
            ],
            "provider",
            True,
        )
        address = ready(provider)["addresses"][0]
        forward = start(
            [cli, "rpc-forward", "--state-dir", state, "--peer", address],
            "forward",
            True,
        )
        relay_address = ready(forward)["rpc"]
        common = ["--runtime", runtime, "--runtime-sha256", runtime_hash]
        probe = run([cli, "devices", *common, "--rpc", relay_address], "devices", 60)
        probe.check_returncode()
        rpc_devices = [
            line.split("\t")[0] for line in probe.stdout.splitlines()
            if line.startswith("RPC")
        ]
        if not rpc_devices:
            raise RuntimeError("RPC device not enumerated")
        rpc_device = rpc_devices[0]
        print("Phase RPC device:", rpc_device, flush=True)

        stranger = start(
            [cli, "rpc-forward", "--state-dir", lab / "stranger", "--peer", address],
            "stranger",
            True,
        )
        refused = run(
            [cli, "devices", *common, "--rpc", ready(stranger)["rpc"]],
            "stranger-probe",
            60,
        )
        if refused.returncode == 0:
            raise RuntimeError("unauthorized identity unexpectedly obtained RPC access")
        print("Unauthorized peer denied", flush=True)

        generation = run(
            [
                cli, "generate", *common, "--rpc", relay_address,
                "--model", model, "--model-sha256", args.model_sha256,
                "--state-dir", state,
                "--prompt", "A sunlit Copenhagen railway station, architectural photography, golden hour",
                "--width", "512", "--height", "512", "--steps", "12", "--seed", "42",
                "--timeout-secs", "180",
                "--backend", args.placement.format(rpc=rpc_device), "--diagnostics",
            ],
            "generation",
            240,
        )
        generation.check_returncode()
        # Diagnostic logs precede the final JSON object.
        result = json.loads(generation.stdout[generation.stdout.rfind("\n{") + 1:])
        print(json.dumps(result, indent=2), flush=True)
        checked = run(
            [cli, "verify", "--state-dir", state, "--run", result["run"]],
            "verify",
            10,
        )
        checked.check_returncode()
        print(checked.stdout, flush=True)
    finally:
        for process, name in reversed(children):
            if process.poll() is None:
                process.send_signal(signal.SIGTERM if name == "helper" else signal.SIGINT)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
        for log in logs:
            log.seek(0)
            print(Path(log.name).name, "tail:", log.read()[-600:], flush=True)
            log.close()


if __name__ == "__main__":
    main()
