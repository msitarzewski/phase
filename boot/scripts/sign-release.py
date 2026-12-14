#!/usr/bin/env python3
"""Phase Boot release signer.

Offline root key -> delegated release key -> signed Contract B boot.json,
signed DHT pointer record and signed USB image digest.

Python standard library plus the `openssl` CLI (OpenSSL 3 or newer with
Ed25519; set PHASE_OPENSSL to pick a binary). Private keys are written once,
mode 0600, and never printed. Every signature is Ed25519.

Formats (shared with phase-verify, phase-discover and LUCID Desktop):
  *.pub        32 raw public key bytes
  keyid        "sha256:" + hex(SHA-256(raw public key))
  canonical()  JSON, sorted keys, separators (",", ":"), ASCII, integers only
  delegation   root signs b"phase-delegation-v1\\n" + canonical(doc - signatures)
  boot.json    Contract B envelope; signer signs SHA-256(signed.data), as
               phase-verify checks today; manifest_version == generation
  DHT record   signer signs b"phase-dht-manifest-v1\\n" + canonical(doc - signatures)
  USB image    signer signs b"phase-boot-usb-v1\\n" + lowercase SHA-256 hex

Subcommands: init-root, delegate, sign-manifest, verify. --self-test runs the
whole chain with throwaway keys in a temporary directory.
"""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from urllib.parse import urlsplit

DELEGATION_DOMAIN = b"phase-delegation-v1\n"
DHT_DOMAIN = b"phase-dht-manifest-v1\n"
USB_DOMAIN = b"phase-boot-usb-v1\n"
DELEGATION_TYPE = "phase-delegation-v1"
DHT_TYPE = "phase-dht-manifest-v1"
# DER SubjectPublicKeyInfo header of every Ed25519 public key (RFC 8410).
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")
CHANNELS = ("stable", "testing", "nightly")
ARCHES = ("x86_64", "arm64")
USAGES = ("boot-manifest", "dht-record", "usb-image")
MANIFEST_SCHEMA_VERSION = "0.1"
MAX_DELEGATION_DAYS = 400
MAX_MANIFEST_DAYS = 90
# phase-discover never trusts a pointer for longer than a day.
DHT_TTL_SECS = 24 * 60 * 60
# Same 2025-01-01 floor the seed init enforces for its RTC.
MIN_EPOCH = 1735689600
MAX_GENERATION = 2**63 - 1
SAFE_URL = re.compile(r"^https://[A-Za-z0-9.-]+(:[0-9]{1,5})?(/[A-Za-z0-9._~/-]*)?$")
HOST_LABEL = re.compile(r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$")
KEYID = re.compile(r"^sha256:[0-9a-f]{64}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")


class SignError(Exception):
    """A refused operation. The message never contains key material."""


def die(message):
    raise SignError(message)


def info(message):
    print(message, flush=True)


#------------------------------------------------------------------------------
# Encoding helpers
#------------------------------------------------------------------------------

def _check_plain(value, where="document"):
    """Only ASCII strings, integers, lists and objects canonicalize identically
    in Python's json and Rust's serde_json."""
    if isinstance(value, bool) or value is None:
        return
    if isinstance(value, int):
        if not -(2**63) <= value <= 2**64 - 1:
            die(f"Integer out of range in {where}")
        return
    if isinstance(value, str):
        if not value.isascii():
            die(f"Non-ASCII string in {where}")
        return
    if isinstance(value, list):
        for item in value:
            _check_plain(item, where)
        return
    if isinstance(value, dict):
        for key, item in value.items():
            if not isinstance(key, str) or not key.isascii():
                die(f"Non-ASCII key in {where}")
            _check_plain(item, where)
        return
    die(f"Unsupported JSON value ({type(value).__name__}) in {where}")


def canonical(value):
    _check_plain(value)
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("ascii")


def b64(data):
    return base64.b64encode(data).decode("ascii")


def unb64(text, what):
    try:
        return base64.b64decode(text, validate=True)
    except (ValueError, TypeError):
        die(f"Invalid base64 in {what}")


def keyid(raw_public):
    return "sha256:" + hashlib.sha256(raw_public).hexdigest()


def rfc3339(epoch):
    return datetime.fromtimestamp(epoch, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_rfc3339(text, what):
    if not isinstance(text, str):
        die(f"Invalid {what}")
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        die(f"Invalid {what}")
    if parsed.tzinfo is None:
        die(f"{what} lacks a UTC offset")
    return int(parsed.timestamp())


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_public(path, data, mode=0o644):
    """Atomically replace a public file (never a private key)."""
    path = Path(path)
    if path.is_symlink():
        die(f"Refusing to write through symlink: {path}")
    tmp = path.with_name(f".{path.name}.tmp{os.getpid()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), mode)
    try:
        with os.fdopen(fd, "wb") as out:
            out.write(data)
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    finally:
        if tmp.exists():
            tmp.unlink()


def write_private(path, pem):
    """Create a private key file exactly once with mode 0600."""
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), 0o600)
    except FileExistsError:
        die(f"Refusing to overwrite existing private key: {path}")
    with os.fdopen(fd, "wb") as out:
        out.write(pem)
    os.chmod(path, 0o600)


def read_json(path, what):
    try:
        raw = Path(path).read_bytes()
    except OSError as error:
        die(f"Cannot read {what}: {error.strerror}")
    if len(raw) > 1024 * 1024:
        die(f"{what} is too large")
    try:
        value = json.loads(raw)
    except ValueError:
        die(f"{what} is not valid JSON")
    if not isinstance(value, dict):
        die(f"{what} is not a JSON object")
    return raw, value


#------------------------------------------------------------------------------
# OpenSSL (Ed25519) wrappers
#------------------------------------------------------------------------------

def openssl_binary():
    exe = os.environ.get("PHASE_OPENSSL") or shutil.which("openssl")
    if not exe:
        die("openssl not found; install OpenSSL 3+ or set PHASE_OPENSSL")
    return exe


def openssl(*args):
    try:
        result = subprocess.run([openssl_binary(), *map(str, args)], check=True,
                                stdin=subprocess.DEVNULL, capture_output=True)
    except subprocess.CalledProcessError as error:
        lines = error.stderr.decode(errors="replace").strip().splitlines()
        hint = lines[-1] if lines else f"exit {error.returncode}"
        die(f"openssl {args[0]} failed ({hint}); Ed25519 needs OpenSSL 3+, not LibreSSL")
    return result.stdout


def generate_private_pem():
    pem = openssl("genpkey", "-algorithm", "Ed25519")
    if not pem.startswith(b"-----BEGIN PRIVATE KEY-----"):
        die("openssl did not return a PKCS#8 Ed25519 key")
    return pem


def check_private_key_file(path):
    path = Path(path)
    if not path.is_file():
        die(f"Private key not found: {path}")
    mode = path.stat().st_mode & 0o777
    if mode & 0o077:
        print(f"WARNING: {path} is readable by other users (mode {mode:04o}); chmod 600 it",
              file=sys.stderr)


def public_from_private(key_path):
    check_private_key_file(key_path)
    der = openssl("pkey", "-in", key_path, "-pubout", "-outform", "DER")
    if len(der) != len(ED25519_SPKI_PREFIX) + 32 or not der.startswith(ED25519_SPKI_PREFIX):
        die(f"Not an Ed25519 private key: {key_path}")
    return der[len(ED25519_SPKI_PREFIX):]


def read_public(path):
    try:
        raw = Path(path).read_bytes()
    except OSError as error:
        die(f"Cannot read public key {path}: {error.strerror}")
    if len(raw) != 32:
        die(f"{path} must hold exactly 32 raw Ed25519 public key bytes")
    return raw


def sign(key_path, message):
    with tempfile.TemporaryDirectory(prefix="phase-sign.") as tmp:
        message_file = Path(tmp) / "message"
        message_file.write_bytes(message)
        signature = openssl("pkeyutl", "-sign", "-rawin", "-inkey", key_path, "-in", message_file)
    if len(signature) != 64:
        die("openssl returned a malformed Ed25519 signature")
    return signature


def verify(raw_public, message, signature):
    """Independent check through openssl's verifier, never our own math."""
    if len(raw_public) != 32 or len(signature) != 64:
        return False
    der = ED25519_SPKI_PREFIX + raw_public
    pem = (b"-----BEGIN PUBLIC KEY-----\n" + base64.encodebytes(der) + b"-----END PUBLIC KEY-----\n")
    with tempfile.TemporaryDirectory(prefix="phase-verify.") as tmp:
        tmp = Path(tmp)
        (tmp / "key.pem").write_bytes(pem)
        (tmp / "message").write_bytes(message)
        (tmp / "sig").write_bytes(signature)
        result = subprocess.run([openssl_binary(), "pkeyutl", "-verify", "-rawin", "-pubin",
                                 "-inkey", tmp / "key.pem", "-in", tmp / "message",
                                 "-sigfile", tmp / "sig"],
                                stdin=subprocess.DEVNULL, capture_output=True)
    return result.returncode == 0


#------------------------------------------------------------------------------
# Validation helpers
#------------------------------------------------------------------------------

def sign_epoch(explicit=None):
    raw = str(explicit) if explicit is not None else os.environ.get("SIGN_EPOCH", "").strip()
    if raw:
        if not raw.isdigit():
            die("SIGN_EPOCH must be a non-negative integer")
        epoch = int(raw)
    else:
        epoch = int(time.time())
    if epoch < MIN_EPOCH or epoch > 0xFFFFFFFF:
        die("Signing time must be between 2025-01-01 and 2106")
    floor = os.environ.get("SOURCE_DATE_EPOCH", "").strip()
    if floor.isdigit() and epoch < int(floor):
        die("SIGN_EPOCH must not be earlier than SOURCE_DATE_EPOCH")
    return epoch


def split_list(values, allowed, what):
    items = []
    for value in values:
        for item in value.split(","):
            item = item.strip()
            if not item:
                continue
            if item == "aarch64":
                item = "arm64"
            if item not in allowed:
                die(f"Invalid {what}: {item!r} (allowed: {', '.join(allowed)})")
            if item not in items:
                items.append(item)
    if not items:
        die(f"At least one {what} is required")
    return sorted(items)


def mirror_base(url, channel, arch):
    """Return https://host[:port]/.../<channel>/<arch> for a mirror root or base."""
    if len(url) > 512 or not SAFE_URL.match(url):
        die(f"Mirror must be a plain https:// URL without credentials, query or "
            f"special characters: {url!r}")
    parts = urlsplit(url)
    host = (parts.hostname or "").lower()
    labels = host.split(".")
    if (len(host) > 253 or len(labels) < 2 or not all(HOST_LABEL.match(label) for label in labels)
            or not re.fullmatch(r"[a-z]{2,63}", labels[-1])):
        die(f"Mirror host must be a DNS name, not an IP literal: {url!r}")
    try:
        port = parts.port
    except ValueError:
        die(f"Invalid mirror port: {url!r}")
    if port is not None and not 1 <= port <= 65535:
        die(f"Invalid mirror port: {url!r}")
    segments = [segment for segment in parts.path.split("/") if segment]
    if any(segment in (".", "..") for segment in segments):
        die(f"Mirror path must not contain dot segments: {url!r}")
    if segments[-2:] != [channel, arch]:
        segments += [channel, arch]
    netloc = host if port is None else f"{host}:{port}"
    return f"https://{netloc}/" + "/".join(segments), f"{host}:{port or 443}"


def generation_value(raw):
    if not str(raw).isdigit():
        die("--generation must be a positive integer")
    value = int(raw)
    if not 1 <= value <= MAX_GENERATION:
        die("--generation must be between 1 and 2^63-1")
    return value


def days_value(raw, maximum, what):
    if not 1 <= raw <= maximum:
        die(f"{what} must be between 1 and {maximum}")
    return raw


#------------------------------------------------------------------------------
# Delegation
#------------------------------------------------------------------------------

def unsigned_fields(document):
    return {key: value for key, value in document.items() if key != "signatures"}


def check_delegation(document, root_public=None, now=None):
    """Validate shape (and, with root_public, the root signature). Returns the
    delegate's raw public key."""
    required = {"type", "root_keyid", "delegate_key", "delegate_keyid", "channels", "arches",
                "usages", "created_at", "not_before", "expires_at", "signatures"}
    missing = required - document.keys()
    if missing:
        die(f"Delegation lacks {', '.join(sorted(missing))}")
    if document["type"] != DELEGATION_TYPE:
        die("Not a phase-delegation-v1 document")
    for name in ("root_keyid", "delegate_keyid"):
        if not isinstance(document[name], str) or not KEYID.match(document[name]):
            die(f"Invalid delegation {name}")
    if not isinstance(document["delegate_key"], str) or not HEX64.match(document["delegate_key"]):
        die("Delegation delegate_key must be 64 lowercase hex characters")
    delegate = bytes.fromhex(document["delegate_key"])
    if keyid(delegate) != document["delegate_keyid"]:
        die("Delegation delegate_keyid does not match delegate_key")
    for name, allowed in (("channels", CHANNELS), ("arches", ARCHES), ("usages", USAGES)):
        values = document[name]
        if (not isinstance(values, list) or not values
                or any(value not in allowed for value in values)
                or values != sorted(set(values))):
            die(f"Delegation {name} must be a sorted list drawn from {', '.join(allowed)}")
    not_before = document["not_before"]
    if isinstance(not_before, bool) or not isinstance(not_before, int) or not_before < MIN_EPOCH:
        die("Invalid delegation not_before")
    expires = parse_rfc3339(document["expires_at"], "delegation expires_at")
    parse_rfc3339(document["created_at"], "delegation created_at")
    if expires <= not_before:
        die("Delegation expires before it starts")
    signatures = document["signatures"]
    if not isinstance(signatures, list) or not signatures:
        die("Delegation is unsigned")
    if root_public is not None:
        if keyid(root_public) != document["root_keyid"]:
            die("Delegation was issued by a different root key")
        message = DELEGATION_DOMAIN + canonical(unsigned_fields(document))
        if not any(isinstance(entry, dict) and entry.get("keyid") == document["root_keyid"]
                   and isinstance(entry.get("sig"), str)
                   and verify(root_public, message, unb64(entry["sig"], "delegation signature"))
                   for entry in signatures):
            die("Delegation root signature is invalid")
    if now is not None and not not_before <= now < expires:
        die("Delegation is not valid at this time")
    return delegate


#------------------------------------------------------------------------------
# Subcommands
#------------------------------------------------------------------------------

def cmd_init_root(args):
    out = Path(args.out_dir)
    name = args.name
    if not re.fullmatch(r"[a-z][a-z0-9-]{0,31}", name):
        die("--name must be a short lowercase identifier")
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    targets = [out / f"{name}.pem", out / f"{name}.pub", out / f"{name}.keyid"]
    existing = [str(path) for path in targets if path.exists() or path.is_symlink()]
    if existing:
        die(f"Refusing to overwrite existing key material: {', '.join(existing)}")
    write_private(targets[0], generate_private_pem())
    raw = public_from_private(targets[0])
    write_public(targets[1], raw)
    write_public(targets[2], (keyid(raw) + "\n").encode())
    info(f"Created {targets[0]} (0600, keep offline), {targets[1]}, {targets[2]}")
    info(f"keyid {keyid(raw)}")
    return 0


def cmd_delegate(args):
    out = Path(args.out_dir)
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    channels = split_list(args.channel, CHANNELS, "channel")
    arches = split_list(args.arch, ARCHES, "arch")
    usages = split_list(args.usage or list(USAGES), USAGES, "usage")
    days = days_value(args.valid_days, MAX_DELEGATION_DAYS, "--valid-days")
    root_public = public_from_private(args.root_key)
    if args.release_key:
        release_key = Path(args.release_key)
    else:
        release_key = out / "release.pem"
        write_private(release_key, generate_private_pem())
    delegate = public_from_private(release_key)
    if delegate == root_public:
        die("The release key must differ from the root key")
    epoch = sign_epoch(args.sign_epoch)
    document = {
        "type": DELEGATION_TYPE,
        "root_keyid": keyid(root_public),
        "delegate_key": delegate.hex(),
        "delegate_keyid": keyid(delegate),
        "channels": channels,
        "arches": arches,
        "usages": usages,
        "created_at": rfc3339(epoch),
        "not_before": epoch,
        "expires_at": rfc3339(epoch + days * 86400),
    }
    signature = sign(args.root_key, DELEGATION_DOMAIN + canonical(document))
    document["signatures"] = [{"keyid": document["root_keyid"], "sig": b64(signature)}]
    check_delegation(document, root_public, epoch)
    write_public(out / "release.pub", delegate)
    write_public(out / "release.keyid", (keyid(delegate) + "\n").encode())
    write_public(out / "delegation.json", (json.dumps(document, indent=2, sort_keys=True) + "\n").encode())
    info(f"Delegated {keyid(delegate)} for {','.join(channels)} / {','.join(arches)} "
         f"until {document['expires_at']}")
    info(f"Wrote {out / 'delegation.json'}, {out / 'release.pub'}"
         + ("" if args.release_key else f", {release_key} (0600)"))
    return 0


def cmd_sign_manifest(args):
    artifacts = Path(args.artifacts_dir)
    if not artifacts.is_dir():
        die(f"Artifacts directory not found: {artifacts}")
    arch = split_list([args.arch], ARCHES, "arch")
    channel = split_list([args.channel], CHANNELS, "channel")
    if len(arch) != 1 or len(channel) != 1:
        die("sign-manifest signs exactly one --arch and one --channel")
    arch, channel = arch[0], channel[0]
    generation = generation_value(args.generation)
    days = days_value(args.valid_days, MAX_MANIFEST_DAYS, "--valid-days")
    if not args.mirror:
        die("At least one --mirror is required")
    bases = []
    for url in args.mirror:
        base = mirror_base(url, channel, arch)
        if base[0] not in [existing for existing, _ in bases]:
            bases.append(base)
    epoch = sign_epoch(args.sign_epoch)
    expires = epoch + days * 86400
    signer = public_from_private(args.signing_key)
    signer_id = keyid(signer)

    if args.delegation:
        _, delegation = read_json(args.delegation, "delegation")
        root_public = read_public(args.root_pub) if args.root_pub else None
        delegate = check_delegation(delegation, root_public)
        if delegate != signer:
            die("--signing-key is not the delegated release key")
        if channel not in delegation["channels"] or arch not in delegation["arches"]:
            die(f"Delegation does not cover {channel}/{arch}")
        if "boot-manifest" not in delegation["usages"]:
            die("Delegation does not allow boot manifests")
        if epoch < delegation["not_before"]:
            die("Signing time is before the delegation starts")
        if expires > parse_rfc3339(delegation["expires_at"], "delegation expires_at"):
            die("Manifest would outlive its delegation; shorten --valid-days or re-delegate")
    allow_dht = not args.delegation or "dht-record" in delegation["usages"]
    allow_usb = not args.delegation or "usb-image" in delegation["usages"]
    usb = Path(args.usb_image) if args.usb_image else artifacts / f"phase-boot-{arch}-usb.img"
    if args.usb_image and not usb.is_file():
        die(f"USB image not found: {usb}")
    if args.usb_image and not allow_usb:
        die("Delegation does not allow USB images")
    if not args.delegation and args.root_pub:
        if read_public(args.root_pub) != signer:
            die("Without --delegation the signing key must be the root key")
        print("WARNING: signing directly with the root key; prefer a delegated release key",
              file=sys.stderr)

    payload = {"version": MANIFEST_SCHEMA_VERSION, "manifest_version": generation,
               "arch": arch, "channel": channel, "created_at": rfc3339(epoch),
               "not_before": epoch, "expires_at": rfc3339(expires), "artifacts": {}}
    for name in ("kernel", "initramfs", "rootfs"):
        path = artifacts / name
        if not path.is_file():
            if name == "rootfs":
                continue
            die(f"Missing artifact: {path}")
        payload["artifacts"][name] = {
            "hash": "sha256:" + file_sha256(path),
            "size": path.stat().st_size,
            "urls": [f"{base}/{name}" for base, _ in bases],
        }
    data = canonical(payload)
    signature = sign(args.signing_key, hashlib.sha256(data).digest())
    envelope = dict(payload, signed={"data": b64(data)},
                    signatures=[{"keyid": signer_id, "sig": b64(signature)}])
    boot_json = (json.dumps(envelope, sort_keys=True) + "\n").encode()
    write_public(artifacts / "boot.json", boot_json)

    record = {
        "channel": channel,
        "arch": arch,
        "manifest_url": bases[0][0] + "/boot.json",
        "http_addr": bases[0][1],
        "manifest_version": str(generation),
        "created_at": rfc3339(epoch),
        "ttl_secs": DHT_TTL_SECS,
        "manifest_sha256": "sha256:" + hashlib.sha256(boot_json).hexdigest(),
        "min_generation": generation,
        "publisher_keyid": signer_id,
    }
    if allow_dht:
        record_sig = sign(args.signing_key, DHT_DOMAIN + canonical(record))
        record["signature"] = b64(record_sig)
        write_public(artifacts / "dht-record.json",
                     (json.dumps(record, indent=2, sort_keys=True) + "\n").encode())
        info(f"Signed {artifacts / 'dht-record.json'}: manifest_sha256={record['manifest_sha256']}")
    else:
        print("WARNING: delegation excludes dht-record; no DHT pointer signed", file=sys.stderr)

    if args.delegation:
        target = artifacts / "delegation.json"
        if not target.exists() or not os.path.samefile(args.delegation, target):
            write_public(target, Path(args.delegation).read_bytes())

    if usb.is_file() and allow_usb:
        digest = file_sha256(usb)
        write_public(usb.with_name(usb.name + ".sha256"), f"{digest}  {usb.name}\n".encode())
        usb_sig = sign(args.signing_key, USB_DOMAIN + digest.encode("ascii"))
        write_public(usb.with_name(usb.name + ".sig"), (b64(usb_sig) + "\n").encode())
        info(f"Signed USB image {usb.name} sha256={digest}")

    info(f"Signed {artifacts / 'boot.json'}: {channel}/{arch} generation {generation}, "
         f"{len(bases)} mirror(s), expires {payload['expires_at']}, key {signer_id}")
    return 0


def verify_tree(artifacts, root_public, now, delegation_path=None):
    """Verify a signed artifacts directory end to end. Returns a summary."""
    artifacts = Path(artifacts)
    trusted = root_public
    scope = None
    if delegation_path is None and (artifacts / "delegation.json").is_file():
        delegation_path = artifacts / "delegation.json"
    if delegation_path is not None:
        _, delegation = read_json(delegation_path, "delegation")
        trusted = check_delegation(delegation, root_public, now)
        scope = delegation
    trusted_id = keyid(trusted)

    boot_raw, envelope = read_json(artifacts / "boot.json", "boot.json")
    if not isinstance(envelope.get("signed"), dict) or not isinstance(envelope.get("signatures"), list):
        die("boot.json is not a signed Contract B envelope")
    data = unb64(envelope["signed"].get("data", ""), "boot.json signed.data")
    try:
        payload = json.loads(data)
    except ValueError:
        die("boot.json signed.data is not JSON")
    outer = {key: value for key, value in envelope.items() if key not in ("signed", "signatures")}
    if payload != outer:
        die("boot.json signed payload mismatch")
    digest = hashlib.sha256(data).digest()
    if not any(isinstance(entry, dict) and isinstance(entry.get("sig"), str)
               and verify(trusted, digest, unb64(entry["sig"], "boot.json signature"))
               for entry in envelope["signatures"]):
        die("boot.json has no valid signature from the trusted key")
    arch, channel = payload["arch"], payload["channel"]
    if scope is not None:
        if arch not in scope["arches"] or channel not in scope["channels"]:
            die("boot.json is outside the delegation scope")
        if "boot-manifest" not in scope["usages"]:
            die("Delegation does not allow boot manifests")
    generation = payload["manifest_version"]
    if not isinstance(generation, int) or generation < 1:
        die("Invalid manifest_version")
    if not payload.get("not_before", 0) <= now < parse_rfc3339(payload["expires_at"], "expires_at"):
        die("boot.json is not valid at this time")
    for name, artifact in payload["artifacts"].items():
        path = artifacts / name
        if not path.is_file():
            die(f"Missing referenced artifact {name} from boot.json")
        if artifact["hash"] != "sha256:" + file_sha256(path) or artifact["size"] != path.stat().st_size:
            die(f"Artifact {name} does not match boot.json")
    summary = [f"boot.json {channel}/{arch} generation {generation} key {trusted_id}"]

    record_path = artifacts / "dht-record.json"
    if record_path.is_file():
        _, record = read_json(record_path, "dht-record.json")
        unsigned = {k: v for k, v in record.items() if k != "signature"}
        message = DHT_DOMAIN + canonical(unsigned)
        sig_str = record.get("signature")
        if (record.get("publisher_keyid") != trusted_id
                or not isinstance(sig_str, str)
                or not verify(trusted, message, unb64(sig_str, "DHT record signature"))):
            die("dht-record.json has no valid signature from the trusted key")
        if record.get("manifest_sha256") != "sha256:" + hashlib.sha256(boot_raw).hexdigest():
            die("dht-record.json points at different boot.json bytes")
        if (record.get("min_generation") != generation or record.get("manifest_version") != str(generation)
                or record.get("arch") != arch or record.get("channel") != channel):
            die("dht-record.json disagrees with boot.json")
        if scope is not None and "dht-record" not in scope["usages"]:
            die("Delegation does not allow DHT records")
        summary.append(f"dht-record.json -> {record['manifest_url']}")

    for sig_path in sorted(artifacts.glob("*.img.sig")):
        image = sig_path.with_name(sig_path.name[:-len(".sig")])
        if not image.is_file():
            die(f"Signature without image: {sig_path.name}")
        digest_hex = file_sha256(image)
        sums_path = sig_path.with_name(image.name + ".sha256")
        if not sums_path.is_file():
            die(f"Missing {sums_path.name}")
        sums = sums_path.read_text().split()
        if sums[:2] != [digest_hex, image.name]:
            die(f"{image.name}.sha256 does not match the image")
        signature = unb64(sig_path.read_text().strip(), f"{sig_path.name}")
        if not verify(trusted, USB_DOMAIN + digest_hex.encode("ascii"), signature):
            die(f"{sig_path.name} is not a valid signature from the trusted key")
        if scope is not None and "usb-image" not in scope["usages"]:
            die("Delegation does not allow USB images")
        summary.append(f"{image.name} sha256={digest_hex}")
    return summary


def cmd_verify(args):
    root_public = read_public(args.root_pub)
    now = sign_epoch(args.now) if args.now is not None else int(time.time())
    for line in verify_tree(args.artifacts_dir, root_public, now, args.delegation):
        info("VERIFIED " + line)
    return 0


#------------------------------------------------------------------------------
# Self-test
#------------------------------------------------------------------------------

def _expect_refusal(argv, needle, label):
    try:
        main(argv)
    except SignError as error:
        if needle not in str(error):
            raise AssertionError(f"{label}: unexpected refusal {error}") from None
    else:
        raise AssertionError(f"{label}: was not refused")
    info(f"PASS refuses {label}")


def _expect_verify_failure(tree, root_pub, now, needle, label):
    try:
        verify_tree(tree, root_pub, now)
    except SignError as error:
        if needle not in str(error):
            raise AssertionError(f"{label}: unexpected failure {error}") from None
    else:
        raise AssertionError(f"{label}: tampering not detected")
    info(f"PASS detects {label}")


def self_test():
    openssl_binary()
    saved_env = {name: os.environ.get(name) for name in ("SIGN_EPOCH", "SOURCE_DATE_EPOCH")}
    os.environ.pop("SOURCE_DATE_EPOCH", None)
    epoch = int(time.time())
    os.environ["SIGN_EPOCH"] = str(epoch)
    try:
        with tempfile.TemporaryDirectory(prefix="phase-sign-selftest.") as tmp:
            tmp = Path(tmp)
            root_dir, release_dir, tree = tmp / "root", tmp / "release", tmp / "stable" / "x86_64"
            tree.mkdir(parents=True)
            main(["init-root", "--out-dir", str(root_dir)])
            assert (root_dir / "root.pem").stat().st_mode & 0o777 == 0o600
            root_pub = read_public(root_dir / "root.pub")
            assert (root_dir / "root.keyid").read_text().strip() == keyid(root_pub)
            info("PASS init-root: 0600 PEM, 32-byte root.pub, keyid")
            _expect_refusal(["init-root", "--out-dir", str(root_dir)], "Refusing to overwrite",
                            "root key overwrite")

            main(["delegate", "--root-key", str(root_dir / "root.pem"), "--out-dir", str(release_dir),
                  "--channel", "stable", "--arch", "x86_64,arm64", "--valid-days", "30"])
            assert (release_dir / "release.pem").stat().st_mode & 0o777 == 0o600
            release_pub = read_public(release_dir / "release.pub")
            _, delegation = read_json(release_dir / "delegation.json", "delegation")
            assert delegation["arches"] == ["arm64", "x86_64"] and delegation["channels"] == ["stable"]
            assert delegation["delegate_key"] == release_pub.hex()
            assert verify(root_pub, DELEGATION_DOMAIN + canonical(unsigned_fields(delegation)),
                          unb64(delegation["signatures"][0]["sig"], "sig"))
            assert not verify(release_pub, DELEGATION_DOMAIN + canonical(unsigned_fields(delegation)),
                              unb64(delegation["signatures"][0]["sig"], "sig"))
            info("PASS delegate: root-signed phase-delegation-v1 verified by openssl")

            (tree / "kernel").write_bytes(os.urandom(4096))
            (tree / "initramfs").write_bytes(os.urandom(8192))
            (tree / "phase-boot-x86_64-usb.img").write_bytes(os.urandom(16384))
            sign_args = ["sign-manifest", "--signing-key", str(release_dir / "release.pem"),
                         "--artifacts-dir", str(tree), "--arch", "x86_64", "--channel", "stable",
                         "--mirror", "https://boot.phasebased.net/stable/x86_64",
                         "--mirror", "https://eu.boot.phasebased.net",
                         "--generation", "7", "--delegation", str(release_dir / "delegation.json"),
                         "--root-pub", str(root_dir / "root.pub")]
            main(sign_args)
            boot_raw, envelope = read_json(tree / "boot.json", "boot.json")
            assert envelope["manifest_version"] == 7 and envelope["not_before"] == epoch
            assert envelope["expires_at"] == rfc3339(epoch + 14 * 86400)
            assert envelope["artifacts"]["kernel"]["urls"] == [
                "https://boot.phasebased.net/stable/x86_64/kernel",
                "https://eu.boot.phasebased.net/stable/x86_64/kernel"]
            assert envelope["signatures"][0]["keyid"] == keyid(release_pub)
            data = base64.b64decode(envelope["signed"]["data"])
            assert verify(release_pub, hashlib.sha256(data).digest(),
                          unb64(envelope["signatures"][0]["sig"], "sig"))
            info("PASS sign-manifest: Contract B boot.json, 2 mirrors, generation 7, SIGN_EPOCH")
            _, record = read_json(tree / "dht-record.json", "record")
            unsigned_record = {k: v for k, v in record.items() if k != "signature"}
            assert verify(release_pub, DHT_DOMAIN + canonical(unsigned_record),
                          unb64(record["signature"], "sig"))
            assert record["manifest_sha256"] == "sha256:" + hashlib.sha256(boot_raw).hexdigest()
            assert record["publisher_keyid"] == keyid(release_pub)
            assert record["min_generation"] == 7
            info("PASS DHT record: phase-dht-manifest-v1 bound to boot.json bytes")
            usb_hex = file_sha256(tree / "phase-boot-x86_64-usb.img")
            assert (tree / "phase-boot-x86_64-usb.img.sha256").read_text() == \
                f"{usb_hex}  phase-boot-x86_64-usb.img\n"
            assert verify(release_pub, USB_DOMAIN + usb_hex.encode(),
                          unb64((tree / "phase-boot-x86_64-usb.img.sig").read_text().strip(), "sig"))
            info("PASS USB digest: phase-boot-usb-v1 signature verified by openssl")
            for line in verify_tree(tree, root_pub, epoch):
                info("PASS verify " + line)

            verifier = os.environ.get("PHASE_VERIFY") or shutil.which("phase-verify")
            if verifier:
                result = subprocess.run([verifier, "--manifest", tree / "boot.json", "--key",
                                         root_dir / "root.pub", "--delegation",
                                         release_dir / "delegation.json", "--require-expiry",
                                         "--min-generation", "7",
                                         "--channel", "stable", "--arch", "x86_64"],
                                        capture_output=True, text=True)
                assert result.returncode == 0 and "VERIFIED" in result.stdout, result.stdout + result.stderr
                info("PASS phase-verify accepts the delegated signed boot.json")
            else:
                info("SKIP phase-verify cross-check (binary not on PATH; set PHASE_VERIFY)")

            base_args = sign_args[:sign_args.index("--generation")]
            _expect_refusal(base_args + ["--generation", "0"], "--generation", "generation 0")
            _expect_refusal([*sign_args[:5], "--arch", "x86_64", "--channel", "testing",
                             *sign_args[9:]], "does not cover", "channel outside delegation")
            _expect_refusal(sign_args + ["--valid-days", "31"], "outlive", "manifest outliving delegation")
            for bad in ("http://boot.phasebased.net", "https://user@boot.phasebased.net",
                        "https://boot.phasebased.net/x;reboot", "https://boot.phasebased.net/../x",
                        "https://192.0.2.1"):
                _expect_refusal([*sign_args[:9], "--mirror", bad, *sign_args[13:]], "Mirror",
                                f"mirror {bad}")
            other = tmp / "other"
            main(["init-root", "--out-dir", str(other), "--name", "rogue"])
            _expect_refusal([*sign_args[:2], str(other / "rogue.pem"), *sign_args[3:]],
                            "not the delegated release key", "undelegated signing key")

            pristine = {path.name: path.read_bytes() for path in tree.iterdir()}

            def restore():
                for name, content in pristine.items():
                    (tree / name).write_bytes(content)

            (tree / "kernel").write_bytes(b"evil kernel")
            _expect_verify_failure(tree, root_pub, epoch, "kernel", "tampered kernel")
            restore()
            outer = json.loads(pristine["boot.json"])
            outer["manifest_version"] = 8
            (tree / "boot.json").write_text(json.dumps(outer))
            _expect_verify_failure(tree, root_pub, epoch, "payload mismatch", "rewritten outer generation")
            restore()
            rewritten = json.loads(pristine["dht-record.json"])
            rewritten["manifest_url"] = "https://evil.example/boot.json"
            (tree / "dht-record.json").write_text(json.dumps(rewritten))
            _expect_verify_failure(tree, root_pub, epoch, "dht-record", "redirected DHT pointer")
            restore()
            (tree / "phase-boot-x86_64-usb.img").write_bytes(b"evil image")
            _expect_verify_failure(tree, root_pub, epoch, "usb.img", "tampered USB image")
            restore()
            _expect_verify_failure(tree, read_public(other / "rogue.pub"), epoch, "different root",
                                   "delegation from another root")
            _expect_verify_failure(tree, root_pub, epoch + 15 * 86400, "not valid", "expired manifest")
            verify_tree(tree, root_pub, epoch)
            info("PASS restored tree verifies again")
    finally:
        for name, value in saved_env.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value
    info("SELF-TEST PASSED")
    return 0


#------------------------------------------------------------------------------
# CLI
#------------------------------------------------------------------------------

def build_parser():
    parser = argparse.ArgumentParser(
        prog="sign-release.py",
        description="Phase Boot offline root + delegated release signer (Ed25519 via openssl).",
        epilog="Signing time comes from SIGN_EPOCH (default: now), independent of "
               "SOURCE_DATE_EPOCH and of the manifest generation.")
    parser.add_argument("--self-test", action="store_true",
                        help="sign and verify a full chain with throwaway keys, then exit")
    sub = parser.add_subparsers(dest="command")

    init = sub.add_parser("init-root", help="create an offline Ed25519 root key")
    init.add_argument("--out-dir", required=True, help="directory for NAME.pem/.pub/.keyid")
    init.add_argument("--name", default="root", help="file stem (default: root; e.g. time, publisher)")
    init.set_defaults(func=cmd_init_root)

    delegate = sub.add_parser("delegate", help="delegate a release key, signed by the root key")
    delegate.add_argument("--root-key", required=True, help="root private key PEM")
    delegate.add_argument("--out-dir", required=True, help="directory for release.* and delegation.json")
    delegate.add_argument("--channel", action="append", required=True,
                          help="channel(s), comma separated or repeated")
    delegate.add_argument("--arch", action="append", required=True,
                          help="architecture(s), e.g. x86_64,arm64")
    delegate.add_argument("--usage", action="append",
                          help=f"allowed usage(s) (default: {','.join(USAGES)})")
    delegate.add_argument("--valid-days", type=int, default=90, help="delegation lifetime (default 90)")
    delegate.add_argument("--release-key", help="re-delegate an existing release key PEM")
    delegate.add_argument("--sign-epoch", help="override SIGN_EPOCH")
    delegate.set_defaults(func=cmd_delegate)

    manifest = sub.add_parser("sign-manifest", help="sign boot.json, dht-record.json and USB digest")
    manifest.add_argument("--signing-key", required=True, help="release (or lab root) private key PEM")
    manifest.add_argument("--artifacts-dir", required=True, help="directory with kernel, initramfs[, rootfs]")
    manifest.add_argument("--arch", required=True, choices=["x86_64", "arm64", "aarch64"])
    manifest.add_argument("--channel", default="stable", choices=CHANNELS)
    manifest.add_argument("--mirror", action="append", default=[],
                          help="HTTPS mirror root or <root>/<channel>/<arch> base; repeat in priority order")
    manifest.add_argument("--generation", required=True, help="monotonic manifest_version (u64 >= 1)")
    manifest.add_argument("--valid-days", type=int, default=14, help="manifest lifetime (default 14)")
    manifest.add_argument("--delegation", help="delegation.json for --signing-key (copied next to boot.json)")
    manifest.add_argument("--root-pub", help="root.pub to check the delegation chain before signing")
    manifest.add_argument("--usb-image",
                          help="USB image to sign [default: ARTIFACTS/phase-boot-ARCH-usb.img if present]")
    manifest.add_argument("--sign-epoch", help="override SIGN_EPOCH")
    manifest.set_defaults(func=cmd_sign_manifest)

    check = sub.add_parser("verify", help="verify a signed artifacts directory against root.pub")
    check.add_argument("--artifacts-dir", required=True)
    check.add_argument("--root-pub", required=True)
    check.add_argument("--delegation", help="default: ARTIFACTS/delegation.json if present")
    check.add_argument("--now", help="verification time (default: now)")
    check.set_defaults(func=cmd_verify)
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    if not getattr(args, "func", None):
        parser.print_help()
        return 2
    return args.func(args)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except SignError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        sys.exit(1)
    except AssertionError as error:
        print(f"SELF-TEST FAILED: {error}", file=sys.stderr)
        sys.exit(1)
