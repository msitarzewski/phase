#!/usr/bin/env python3
"""Validate, audit, and update LUCID Desktop's pinned managed runtime manifest.

Modes:
  --verify-local    Offline schema and SHA-256 format verification (used in PR CI).
  --check-upstream  Check pinned hashes against nodejs.org SHASUMS256.txt and
                    detect newer LTS / security releases on the tracked major line.
  --update          Update apps/lucid-desktop/src-tauri/managed-runtimes.json to
                    the latest official release on the tracked LTS line.

Exit codes:
  0  Manifest valid and up-to-date.
  1  Validation, network, or SHA-256 integrity error.
  2  Newer routine LTS patch available (--check-upstream).
  3  Newer SECURITY LTS patch available (--check-upstream).
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST_PATH = ROOT / "apps" / "lucid-desktop" / "src-tauri" / "managed-runtimes.json"
INDEX_URL = "https://nodejs.org/dist/index.json"
REQUIRED_TARGETS = (
    ("win-x64", "zip"),
    ("win-arm64", "zip"),
    ("darwin-arm64", "tar.gz"),
    ("darwin-x64", "tar.gz"),
    ("linux-x64", "tar.gz"),
    ("linux-arm64", "tar.gz"),
)
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
SAFE_FILENAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def parse_semver(version: str) -> tuple[int, int, int]:
    cleaned = version.lstrip("v")
    match = SEMVER_RE.match(cleaned)
    if not match:
        raise ValueError(f"invalid semver: {version!r}")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def fetch_text(url: str) -> str:
    req = urllib.request.Request(
        url,
        headers={"User-Agent": "LUCID-Runtime-Maintenance/1.0"},
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        if resp.status != 200:
            raise RuntimeError(f"HTTP {resp.status} fetching {url}")
        return resp.read().decode("utf-8")


def parse_shasums(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in text.splitlines():
        parts = line.strip().split()
        if len(parts) == 2 and SHA256_RE.match(parts[0]):
            out[parts[1]] = parts[0]
    return out


def load_and_verify_local(path: Path) -> dict:
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("schema_version") != 1:
        raise ValueError(f"unsupported schema_version: {data.get('schema_version')!r}")

    node = data.get("node_lts")
    if not isinstance(node, dict):
        raise ValueError("missing node_lts object")

    version = str(node.get("version", ""))
    major, _, _ = parse_semver(version)

    track = str(node.get("track", ""))
    if track != f"v{major}.x":
        raise ValueError(f"track {track!r} does not match version {version!r}")

    codename = str(node.get("codename", "")).strip()
    if not codename:
        raise ValueError("codename must be non-empty")

    for date_field in ("eol", "released_at"):
        dt.date.fromisoformat(str(node.get(date_field, "")))

    expected_base = f"https://nodejs.org/dist/v{version}"
    if node.get("base_url") != expected_base:
        raise ValueError(f"base_url {node.get('base_url')!r} != {expected_base!r}")

    artifacts = node.get("artifacts")
    if not isinstance(artifacts, dict):
        raise ValueError("missing artifacts map")

    for target, ext in REQUIRED_TARGETS:
        entry = artifacts.get(target)
        if not isinstance(entry, dict):
            raise ValueError(f"missing artifact for target {target!r}")
        expected_name = f"node-v{version}-{target}.{ext}"
        filename = str(entry.get("filename", ""))
        sha256 = str(entry.get("sha256", ""))
        if filename != expected_name or not SAFE_FILENAME_RE.match(filename):
            raise ValueError(f"artifact filename for {target!r} is {filename!r}, expected {expected_name!r}")
        if not SHA256_RE.match(sha256):
            raise ValueError(f"invalid SHA-256 hex for {target!r}: {sha256!r}")

    verify_sd_cli(data.get("sd_cli"))
    return data


def verify_sd_cli(release: dict) -> None:
    if not isinstance(release, dict):
        raise ValueError("missing sd_cli release")
    tag = release.get("release")
    if not isinstance(tag, str) or not re.fullmatch(r"master-\d+-[0-9a-f]{7,40}", tag):
        raise ValueError("invalid sd_cli release tag")
    origin = f"https://github.com/leejet/stable-diffusion.cpp/releases/download/{tag}"
    if release.get("base_url") != origin:
        raise ValueError("invalid sd_cli release origin")
    artifacts = release.get("artifacts")
    if not isinstance(artifacts, dict) or set(artifacts) != {"darwin-arm64", "linux-x64", "win-x64"}:
        raise ValueError("invalid sd_cli platform pins")
    def safe_name(name: str) -> bool:
        return name not in (".", "..") and bool(SAFE_FILENAME_RE.fullmatch(name))
    def positive_size(value: int, cap: int) -> bool:
        return type(value) is int and 0 < value <= cap
    for target, asset in artifacts.items():
        filename = asset.get("filename", "")
        binary = "sd-cli.exe" if target == "win-x64" else "sd-cli"
        if (
            not safe_name(filename)
            or not filename.startswith(f"sd-master-{tag.rsplit('-', 1)[1]}-bin-")
            or not filename.endswith(".zip")
            or asset.get("binary") != binary
            or not SHA256_RE.fullmatch(asset.get("sha256", ""))
            or not SHA256_RE.fullmatch(asset.get("binary_sha256", ""))
            or not positive_size(asset.get("size_bytes"), 128 * 1024 * 1024)
        ):
            raise ValueError(f"invalid sd_cli archive pin for {target}")
        files = asset.get("files")
        if not isinstance(files, dict) or not 1 <= len(files) <= 128 or binary not in files:
            raise ValueError(f"invalid sd_cli members for {target}")
        total = 0
        for name, pin in files.items():
            if (
                not safe_name(name)
                or name in {"sd-server", "sd-server.exe", "start-server.sh", "start-server.bat"}
                or not SHA256_RE.fullmatch(pin.get("sha256", ""))
                or not positive_size(pin.get("size_bytes"), 256 * 1024 * 1024)
            ):
                raise ValueError(f"invalid sd_cli member pin for {target}: {name}")
            total += pin["size_bytes"]
        if total > 256 * 1024 * 1024 or files[binary]["sha256"] != asset["binary_sha256"]:
            raise ValueError(f"invalid sd_cli binary pin or extraction size for {target}")


def find_track_releases(index_entries: list[dict], major: int) -> list[dict]:
    matched = []
    prefix = f"v{major}."
    for entry in index_entries:
        ver = str(entry.get("version", ""))
        if ver.startswith(prefix) and entry.get("lts"):
            matched.append(entry)
    matched.sort(key=lambda e: parse_semver(str(e["version"])), reverse=True)
    return matched


def check_upstream(data: dict) -> dict:
    node = data["node_lts"]
    pinned_ver = str(node["version"])
    pinned_tuple = parse_semver(pinned_ver)
    major = pinned_tuple[0]

    # 1. Verify pinned SHA-256s match live SHASUMS256.txt for the pinned release.
    pinned_sums = parse_shasums(fetch_text(f"{node['base_url']}/SHASUMS256.txt"))
    for target, _ in REQUIRED_TARGETS:
        entry = node["artifacts"][target]
        live_hash = pinned_sums.get(entry["filename"])
        if live_hash != entry["sha256"]:
            raise RuntimeError(
                f"SHA-256 drift for pinned {entry['filename']}: "
                f"manifest={entry['sha256']} upstream={live_hash}"
            )

    # 2. Query nodejs.org/dist/index.json for newer releases on the tracked LTS line.
    index_entries = json.loads(fetch_text(INDEX_URL))
    track_releases = find_track_releases(index_entries, major)
    if not track_releases:
        raise RuntimeError(f"no LTS releases found on track v{major}.x in {INDEX_URL}")

    latest = track_releases[0]
    latest_ver = str(latest["version"]).lstrip("v")
    latest_tuple = parse_semver(latest_ver)

    newer_releases = [
        r for r in track_releases if parse_semver(str(r["version"])) > pinned_tuple
    ]
    security_update = any(bool(r.get("security")) for r in newer_releases)

    eol_date = dt.date.fromisoformat(str(node["eol"]))
    days_to_eol = (eol_date - dt.date.today()).days

    return {
        "track": node["track"],
        "codename": node["codename"],
        "pinned_version": pinned_ver,
        "latest_version": latest_ver,
        "latest_released_at": str(latest.get("date", "")),
        "update_available": latest_tuple > pinned_tuple,
        "security_update": security_update,
        "missed_release_count": len(newer_releases),
        "eol": str(node["eol"]),
        "days_to_eol": days_to_eol,
        "eol_warning": days_to_eol <= 90,
        "pinned_hashes_verified": True,
    }


def update_manifest(path: Path, data: dict) -> dict:
    node = data["node_lts"]
    major = parse_semver(str(node["version"]))[0]
    index_entries = json.loads(fetch_text(INDEX_URL))
    track_releases = find_track_releases(index_entries, major)
    if not track_releases:
        raise RuntimeError(f"no LTS releases found on track v{major}.x")

    latest = track_releases[0]
    latest_ver = str(latest["version"]).lstrip("v")
    base_url = f"https://nodejs.org/dist/v{latest_ver}"
    sums = parse_shasums(fetch_text(f"{base_url}/SHASUMS256.txt"))

    new_artifacts: dict[str, dict[str, str]] = {}
    for target, ext in REQUIRED_TARGETS:
        filename = f"node-v{latest_ver}-{target}.{ext}"
        sha256 = sums.get(filename)
        if not sha256 or not SHA256_RE.match(sha256):
            raise RuntimeError(f"missing or invalid SHA-256 for {filename} in {base_url}/SHASUMS256.txt")
        new_artifacts[target] = {"filename": filename, "sha256": sha256}

    updated = {
        **data,
        "schema_version": 1,
        "node_lts": {
            "track": f"v{major}.x",
            "codename": str(latest.get("lts") or node["codename"]),
            "eol": str(node["eol"]),
            "version": latest_ver,
            "released_at": str(latest.get("date", "")),
            "base_url": base_url,
            "artifacts": new_artifacts,
        },
    }
    path.write_text(json.dumps(updated, indent=2) + "\n", encoding="utf-8")
    load_and_verify_local(path)
    return updated


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--manifest",
        type=Path,
        default=MANIFEST_PATH,
        help="Path to managed-runtimes.json",
    )
    parser.add_argument("--verify-local", action="store_true", help="Offline schema & hash format check")
    parser.add_argument("--check-upstream", action="store_true", help="Audit against nodejs.org upstream")
    parser.add_argument("--update", action="store_true", help="Bump manifest to latest tracked LTS release")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = parser.parse_args()

    if not (args.verify_local or args.check_upstream or args.update):
        args.verify_local = True

    try:
        data = load_and_verify_local(args.manifest)
    except Exception as exc:
        print(f"ERROR: local manifest verification failed: {exc}", file=sys.stderr)
        return 1

    if args.update:
        try:
            old_ver = data["node_lts"]["version"]
            updated = update_manifest(args.manifest, data)
            new_ver = updated["node_lts"]["version"]
            if args.json:
                print(json.dumps({"old_version": old_ver, "new_version": new_ver, "manifest": str(args.manifest)}, indent=2))
            else:
                print(f"Updated {args.manifest} from v{old_ver} to v{new_ver} (all 6 SHA-256 hashes verified).")
            return 0
        except Exception as exc:
            print(f"ERROR: update failed: {exc}", file=sys.stderr)
            return 1

    if args.check_upstream:
        try:
            report = check_upstream(data)
        except Exception as exc:
            print(f"ERROR: upstream check failed: {exc}", file=sys.stderr)
            return 1

        if args.json:
            print(json.dumps(report, indent=2))
        else:
            status = "UP TO DATE"
            if report["security_update"]:
                status = "SECURITY UPDATE AVAILABLE"
            elif report["update_available"]:
                status = "UPDATE AVAILABLE"
            print(
                f"Managed Node.js {report['track']} ({report['codename']}): "
                f"pinned=v{report['pinned_version']} latest=v{report['latest_version']} "
                f"status={status} eol={report['eol']} ({report['days_to_eol']}d remaining)"
            )

        if report["security_update"]:
            return 3
        if report["update_available"] or report["eol_warning"]:
            return 2
        return 0

    if args.json:
        print(
            json.dumps(
                {
                    "valid": True,
                    "version": data["node_lts"]["version"],
                    "track": data["node_lts"]["track"],
                    "targets": [t for t, _ in REQUIRED_TARGETS],
                    "sd_cli_release": data["sd_cli"]["release"],
                    "sd_cli_targets": sorted(data["sd_cli"]["artifacts"]),
                },
                indent=2,
            )
        )
    else:
        print(
            f"OK: {args.manifest.name} valid "
            f"(Node.js v{data['node_lts']['version']} {data['node_lts']['codename']}, "
            f"{len(REQUIRED_TARGETS)} pinned SHA-256 targets; "
            f"sd-cli {data['sd_cli']['release']}, {len(data['sd_cli']['artifacts'])} pinned distributions)."
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
