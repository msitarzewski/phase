//! Phase Verify - Boot manifest signature verification
//!
//! Verifies Ed25519 signatures on Phase Boot manifests.
//! Used in initramfs to validate manifests before fetching artifacts.
//!
//! Usage:
//!   phase-verify --manifest manifest.json
//!   phase-verify --manifest manifest.json --key targets.pub --check-version /cache/version

use anyhow::{ensure, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::{DateTime, Utc};
use clap::Parser;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use tracing::{info, warn, Level};
use tracing_subscriber::FmtSubscriber;

/// Phase Verify - Boot manifest signature verification
#[derive(Parser, Debug)]
#[command(name = "phase-verify")]
#[command(about = "Verify Phase Boot manifest signatures")]
#[command(version)]
struct Args {
    /// Path to manifest JSON file
    #[arg(short, long)]
    manifest: PathBuf,

    /// Path to targets public key (optional, uses embedded key if not provided)
    #[arg(short, long)]
    key: Option<PathBuf>,

    /// Require the signed manifest to target this release channel
    #[arg(long)]
    channel: Option<String>,

    /// Require the signed manifest to target this CPU architecture
    #[arg(long)]
    arch: Option<String>,

    /// Reject manifests with no expiration (required for network boot)
    #[arg(long)]
    require_expiry: bool,

    /// Minimum UTC Unix timestamp floor for expiry checks (defeats clockless/dead-CMOS replay)
    #[arg(long)]
    not_before: Option<i64>,

    /// Path to cached version file for rollback protection
    #[arg(long)]
    check_version: Option<PathBuf>,

    /// Update cached version after successful verification
    #[arg(long)]
    update_version: bool,

    /// Output format (text, json)
    #[arg(short, long, default_value = "text")]
    format: String,

    /// Quiet mode (exit code only)
    #[arg(short, long)]
    quiet: bool,
}

/// Boot manifest structure
#[derive(Debug, Deserialize, Serialize)]
struct Manifest {
    version: String,
    manifest_version: u64,
    channel: String,
    arch: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
    artifacts: Artifacts,
    #[serde(default)]
    cmdline: Option<String>,
}

// Keep the complete JSON object, including fields unknown to this version.
// Comparing only reserialized typed fields would drop e.g. artifact IDs.
#[derive(Deserialize)]
struct Envelope {
    signatures: Vec<ManifestSignature>,
    signed: SignedData,
    #[serde(flatten)]
    payload: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Artifacts {
    kernel: Artifact,
    initramfs: Artifact,
    #[serde(default)]
    rootfs: Option<Artifact>,
    #[serde(default)]
    dtbs: Option<std::collections::HashMap<String, Artifact>>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Artifact {
    hash: String,
    size: u64,
    urls: Vec<String>,
    #[serde(default)]
    ipfs: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ManifestSignature {
    keyid: String,
    sig: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct SignedData {
    data: String,
}

/// Verification result
#[derive(Debug, Serialize)]
struct VerificationResult {
    status: String,
    manifest_version: u64,
    channel: String,
    arch: String,
    key_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Embedded root public key (placeholder - replace in production)
/// This is a development key - real deployments embed the actual root key
const EMBEDDED_ROOT_KEY: &[u8] = include_bytes!("../../keys/root.pub.placeholder");

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Initialize logging
    if !args.quiet {
        let subscriber = FmtSubscriber::builder()
            .with_max_level(Level::INFO)
            .with_target(false)
            .compact()
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    }

    // Load manifest
    let manifest_content = fs::read_to_string(&args.manifest)
        .map_err(|e| anyhow::anyhow!("Failed to read manifest: {}", e))?;

    let manifest: Manifest = serde_json::from_str(&manifest_content)
        .map_err(|e| anyhow::anyhow!("Failed to parse manifest: {}", e))?;

    if !args.quiet {
        info!(
            "Verifying manifest v{} ({}/{})",
            manifest.manifest_version, manifest.channel, manifest.arch
        );
    }

    // Check rollback protection
    if let Some(version_path) = &args.check_version {
        if version_path.try_exists()? {
            let cached_version: u64 = fs::read_to_string(version_path)?
                .trim()
                .parse()
                .context("Invalid rollback counter")?;

            if manifest.manifest_version < cached_version {
                let result = VerificationResult {
                    status: "FAILED".to_string(),
                    manifest_version: manifest.manifest_version,
                    channel: manifest.channel.clone(),
                    arch: manifest.arch.clone(),
                    key_id: "N/A".to_string(),
                    error: Some(format!(
                        "Rollback detected: manifest v{} < cached v{}",
                        manifest.manifest_version, cached_version
                    )),
                };
                output_result(&args, &result)?;
                std::process::exit(1);
            }
        }
    }

    // Load verification key
    let key_bytes = if let Some(key_path) = &args.key {
        fs::read(key_path).map_err(|e| anyhow::anyhow!("Failed to read key file: {}", e))?
    } else {
        // Use embedded key
        if EMBEDDED_ROOT_KEY == b"PLACEHOLDER" {
            if !args.quiet {
                warn!("No embedded key and no --key provided");
            }
            let result = VerificationResult {
                status: "FAILED".to_string(),
                manifest_version: manifest.manifest_version,
                channel: manifest.channel.clone(),
                arch: manifest.arch.clone(),
                key_id: "N/A".to_string(),
                error: Some("No verification key available".to_string()),
            };
            output_result(&args, &result)?;
            std::process::exit(1);
        }
        EMBEDDED_ROOT_KEY.to_vec()
    };

    // Parse public key
    let verifying_key = parse_public_key(&key_bytes)?;

    let envelope: Envelope = serde_json::from_str(&manifest_content)?;
    let verification = verify_manifest_at(envelope, &verifying_key, Utc::now(), &args);

    if let Ok(verified_keyid) = &verification {
        // Update cached version if requested
        if args.update_version {
            if let Some(version_path) = &args.check_version {
                if let Some(parent) = version_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(version_path, manifest.manifest_version.to_string())?;
                if !args.quiet {
                    info!("Updated cached version to {}", manifest.manifest_version);
                }
            }
        }

        let result = VerificationResult {
            status: "VERIFIED".to_string(),
            manifest_version: manifest.manifest_version,
            channel: manifest.channel,
            arch: manifest.arch,
            key_id: verified_keyid.clone(),
            error: None,
        };
        output_result(&args, &result)?;
        std::process::exit(0);
    } else {
        let result = VerificationResult {
            status: "FAILED".to_string(),
            manifest_version: manifest.manifest_version,
            channel: manifest.channel,
            arch: manifest.arch,
            key_id: "none".to_string(),
            error: verification.err().map(|e| e.to_string()),
        };
        output_result(&args, &result)?;
        std::process::exit(1);
    }
}

/// Parse public key from bytes (supports raw 32-byte or hex-encoded)
fn parse_public_key(bytes: &[u8]) -> anyhow::Result<VerifyingKey> {
    // Try as raw 32-byte key
    if bytes.len() == 32 {
        let key_bytes: [u8; 32] = bytes.try_into()?;
        return Ok(VerifyingKey::from_bytes(&key_bytes)?);
    }

    // Try as hex-encoded (64 chars)
    let hex_str = String::from_utf8_lossy(bytes);
    let hex_str = hex_str.trim();
    if hex_str.len() == 64 {
        let decoded = hex::decode(hex_str)?;
        let key_bytes: [u8; 32] = decoded
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid key length"))?;
        return Ok(VerifyingKey::from_bytes(&key_bytes)?);
    }

    // Try as base64
    if let Ok(decoded) = BASE64.decode(hex_str.as_bytes()) {
        if decoded.len() == 32 {
            let key_bytes: [u8; 32] = decoded
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid key length"))?;
            return Ok(VerifyingKey::from_bytes(&key_bytes)?);
        }
    }

    Err(anyhow::anyhow!(
        "Could not parse public key (expected 32 bytes raw, 64 hex chars, or base64)"
    ))
}

fn verify_manifest_at(
    envelope: Envelope,
    verifying_key: &VerifyingKey,
    now: DateTime<Utc>,
    args: &Args,
) -> anyhow::Result<String> {
    ensure!(!verifying_key.is_weak(), "Weak Ed25519 public key");
    let data = BASE64.decode(envelope.signed.data)?;
    let digest = Sha256::digest(&data);
    let _valid = envelope
        .signatures
        .into_iter()
        .find(|entry| {
            BASE64
                .decode(&entry.sig)
                .ok()
                .and_then(|bytes| Signature::from_slice(&bytes).ok())
                .is_some_and(|sig| verifying_key.verify_strict(&digest, &sig).is_ok())
        })
        .context("No valid signature found")?;

    // Authenticate the original bytes, then compare JSON independently of key order.
    let payload: serde_json::Value = serde_json::from_slice(&data)?;
    ensure!(
        payload.as_object() == Some(&envelope.payload),
        "Signed payload mismatch"
    );
    let manifest: Manifest = serde_json::from_slice(&data)?;
    ensure!(manifest.manifest_version > 0, "Invalid manifest version");
    if let Some(channel) = &args.channel {
        ensure!(channel == &manifest.channel, "Channel mismatch");
    }
    if let Some(arch) = &args.arch {
        ensure!(
            arch == &manifest.arch
                || matches!(
                    (arch.as_str(), manifest.arch.as_str()),
                    ("arm64", "aarch64") | ("aarch64", "arm64")
                ),
            "Architecture mismatch"
        );
    }
    let effective_now = match args.not_before {
        Some(ts) => {
            let floor = DateTime::from_timestamp(ts, 0).context("Invalid not_before")?;
            now.max(floor)
        }
        None => now,
    };
    if let Some(expires) = &manifest.expires_at {
        let deadline = DateTime::parse_from_rfc3339(expires).context("Invalid expires_at")?;
        ensure!(effective_now < deadline, "Manifest expired");
    } else {
        ensure!(
            !args.require_expiry && !envelope.payload.contains_key("expires_at"),
            "Missing expires_at"
        );
    }
    let key_fp = hex::encode(Sha256::digest(verifying_key.as_bytes()));
    Ok(format!("sha256:{}", &key_fp[..16]))
}

/// Output verification result
fn output_result(args: &Args, result: &VerificationResult) -> anyhow::Result<()> {
    if args.quiet {
        return Ok(());
    }

    if args.format == "json" {
        println!("{}", serde_json::to_string_pretty(result)?);
    } else if result.status == "VERIFIED" {
        println!("VERIFIED");
        println!("  Version: {}", result.manifest_version);
        println!("  Channel: {}", result.channel);
        println!("  Arch:    {}", result.arch);
        println!("  Key:     {}", result.key_id);
    } else {
        println!("FAILED");
        if let Some(error) = &result.error {
            println!("  Error: {}", error);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::{json, Value};

    fn signed(expiry: &str) -> (Value, VerifyingKey) {
        let key = SigningKey::from_bytes(&[17; 32]);
        let artifact = json!({"id":"linux", "hash":format!("sha256:{}", "a".repeat(64)),
            "size":14, "urls":["https://example.org/image"]});
        let mut object = json!({"version":"0.1","manifest_version":3,"channel":"stable","arch":"arm64",
            "expires_at":expiry, "artifacts":{"kernel":artifact,"initramfs":artifact}});
        let data = serde_json::to_vec(&object).unwrap();
        let sig = key.sign(&Sha256::digest(&data));
        object["signed"] = json!({"data":BASE64.encode(&data)});
        object["signatures"] = json!([{"keyid":"test", "sig":BASE64.encode(sig.to_bytes())}]);
        (object, key.verifying_key())
    }

    fn check(object: Value, key: &VerifyingKey) -> anyhow::Result<String> {
        let args = Args::parse_from([
            "phase-verify",
            "--manifest",
            "unused",
            "--require-expiry",
            "--channel",
            "stable",
            "--arch",
            "aarch64",
        ]);
        verify_manifest_at(
            serde_json::from_value(object)?,
            key,
            "2030-01-01T00:00:00Z".parse()?,
            &args,
        )
    }

    #[test]
    fn valid_signature_and_future_expiry() {
        let (object, key) = signed("2030-01-01T00:00:01Z");
        let fp = check(object, &key).unwrap();
        assert!(fp.starts_with("sha256:") && fp.len() == 7 + 16, "{fp}");
    }

    #[test]
    fn rejects_manifest_older_than_not_before_floor() {
        let (object, key) = signed("2026-12-12T00:00:00Z");
        let args = Args::parse_from([
            "phase-verify",
            "--manifest",
            "unused",
            "--require-expiry",
            "--not-before",
            "1797096705",
            "--channel",
            "stable",
            "--arch",
            "aarch64",
        ]);
        // Even with a clockless system time at Unix epoch 1970, --not-before enforces the floor.
        let err = verify_manifest_at(
            serde_json::from_value(object).unwrap(),
            &key,
            DateTime::from_timestamp(0, 0).unwrap(),
            &args,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "Manifest expired");
    }

    #[test]
    fn every_unsigned_outer_change_fails() {
        let (original, key) = signed("2031-01-01T00:00:00Z");
        for path in [
            "/artifacts/kernel/hash",
            "/artifacts/kernel/id",
            "/artifacts/kernel/size",
            "/artifacts/initramfs/urls/0",
            "/manifest_version",
            "/expires_at",
            "/arch",
            "/channel",
        ] {
            let mut changed = original.clone();
            let field = changed.pointer_mut(path).unwrap();
            *field = if field.is_number() {
                json!(123)
            } else {
                json!("changed")
            };
            assert_eq!(
                check(changed, &key).unwrap_err().to_string(),
                "Signed payload mismatch",
                "{path}"
            );
        }
    }

    #[test]
    fn rejects_expired_including_exact_instant_and_offsets() {
        for time in ["2029-12-31T23:59:59Z", "2030-01-01T01:00:00+01:00"] {
            let (object, key) = signed(time);
            assert_eq!(
                check(object, &key).unwrap_err().to_string(),
                "Manifest expired"
            );
        }
    }

    #[test]
    fn rejects_malformed_expiry() {
        let (object, key) = signed("tomorrow");
        assert_eq!(
            check(object, &key).unwrap_err().to_string(),
            "Invalid expires_at"
        );
    }

    #[test]
    fn rejects_weak_key() {
        let (object, _) = signed("2031-01-01T00:00:00Z");
        let mut identity = [0; 32];
        identity[0] = 1;
        let weak = VerifyingKey::from_bytes(&identity).unwrap();
        assert_eq!(
            check(object, &weak).unwrap_err().to_string(),
            "Weak Ed25519 public key"
        );
    }

    #[test]
    fn invalid_signature() {
        let (object, _) = signed("2031-01-01T00:00:00Z");
        let other = SigningKey::from_bytes(&[19; 32]).verifying_key();
        assert_eq!(
            check(object, &other).unwrap_err().to_string(),
            "No valid signature found"
        );
    }

    #[test]
    fn rejects_noncanonical_scalar() {
        let (mut object, key) = signed("2031-01-01T00:00:00Z");
        let sig = &mut object["signatures"][0]["sig"];
        let mut raw = BASE64.decode(sig.as_str().unwrap()).unwrap();
        // S + group order represents the same scalar, but is not canonical.
        let order = hex::decode("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010")
            .unwrap();
        let mut carry = 0u16;
        for (byte, add) in raw[32..].iter_mut().zip(order) {
            let sum = u16::from(*byte) + u16::from(add) + carry;
            *byte = sum as u8;
            carry = sum >> 8;
        }
        *sig = json!(BASE64.encode(raw));
        assert_eq!(
            check(object, &key).unwrap_err().to_string(),
            "No valid signature found"
        );
    }
}
