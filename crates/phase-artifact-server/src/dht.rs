// SPDX-License-Identifier: Apache-2.0

//! Kademlia DHT advertisements for artifacts served by this crate.
//!
//! Two key namespaces are defined:
//!
//! 1. **Boot manifests** — `/phase/<channel>/<arch>/manifest` — the original
//!    Phase Boot scheme, kept unchanged so existing USB images still resolve
//!    providers via the DHT.
//! 2. **Content-addressed blobs** — `/phase/blob/<sha256_hex>` — new in M6.
//!    Lets a peer announce "I have the blob with this hash and you can fetch
//!    it from this HTTP address" without forcing channel/arch semantics on
//!    the workload.
//!
//! A boot manifest record is only a pointer. Anyone who can write to the DHT
//! can publish one, so [`decode_manifest_record`] checks shape, channel,
//! architecture and freshness, and the caller still applies its URL transport
//! policy. Trust comes from the signed manifest the URL serves, which the boot
//! client verifies before it uses a single byte.

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use libp2p::kad::RecordKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// DHT record advertising a Phase Boot manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRecord {
    /// Channel (stable, testing, dev).
    pub channel: String,
    /// Architecture (arm64, x86_64).
    pub arch: String,
    /// HTTP(S) URL where the manifest can be fetched.
    pub manifest_url: String,
    /// Provider's HTTP address (`host:port`).
    pub http_addr: String,
    /// Manifest version for cache invalidation.
    pub manifest_version: String,
    /// Record creation timestamp (ISO 8601).
    pub created_at: String,
    /// Record TTL in seconds.
    pub ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher_keyid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Default TTL for manifest records (1 hour).
pub const DEFAULT_MANIFEST_TTL: u64 = 3600;

/// Refresh interval — half the TTL, by convention.
pub const MANIFEST_REFRESH_INTERVAL: u64 = DEFAULT_MANIFEST_TTL / 2;

/// Longest TTL a discovery client accepts. A record that claims to stay valid
/// for longer is treated as stale so a pointer cannot outlive a day.
pub const MAX_MANIFEST_TTL: u64 = 24 * 60 * 60;

/// Clock difference between provider and client that freshness checks
/// tolerate, in both directions. A boot client runs before any time sync, and
/// a machine whose RTC keeps local time reads as UTC off by its zone offset
/// (up to 14 hours). The signed manifest behind the URL carries the real
/// expiry and replay checks; record freshness only bounds how old a pointer
/// can be.
pub const MAX_RECORD_CLOCK_SKEW_SECS: u64 = 14 * 60 * 60;

/// Largest DHT value [`decode_manifest_record`] will parse.
pub const MAX_MANIFEST_RECORD_BYTES: usize = 8 * 1024;

/// Longest manifest URL a record may carry.
pub const MAX_MANIFEST_URL_BYTES: usize = 2048;

/// Longest channel or architecture label allowed in a DHT key.
pub const MAX_DHT_LABEL_BYTES: usize = 32;

impl ManifestRecord {
    /// Build a fresh manifest record for the given channel/arch that points
    /// at this provider's legacy `/<channel>/<arch>/manifest.json` route.
    pub fn new(channel: String, arch: String, http_addr: String, manifest_version: String) -> Self {
        let manifest_url = format!("http://{}/{}/{}/manifest.json", http_addr, channel, arch);
        Self::for_manifest_url(channel, arch, manifest_url, http_addr, manifest_version)
    }

    /// Build a fresh record that advertises an explicit manifest URL, such as
    /// a signed boot manifest served from another path or host.
    pub fn for_manifest_url(
        channel: String,
        arch: String,
        manifest_url: String,
        http_addr: String,
        manifest_version: String,
    ) -> Self {
        Self {
            channel,
            arch,
            manifest_url,
            http_addr,
            manifest_version,
            created_at: Utc::now().to_rfc3339(),
            ttl_secs: DEFAULT_MANIFEST_TTL,
            manifest_sha256: None,
            min_generation: None,
            publisher_keyid: None,
            signature: None,
        }
    }

    /// DHT key for boot manifest lookup. Format:
    /// `/phase/<channel>/<arch>/manifest`, with `aarch64` written as `arm64`
    /// (see [`canonical_arch`]) so both spellings meet under one key.
    pub fn dht_key(channel: &str, arch: &str) -> RecordKey {
        let key_str = format!("/phase/{}/{}/manifest", channel, canonical_arch(arch));
        RecordKey::new(&key_str.into_bytes())
    }

    /// DHT key for this record.
    pub fn key(&self) -> RecordKey {
        Self::dht_key(&self.channel, &self.arch)
    }

    /// Serialise to bytes for DHT storage.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).context("Failed to serialize manifest record")
    }

    /// Deserialise from DHT bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("Failed to deserialize manifest record")
    }

    /// Enforce a TTL within `1..=MAX_MANIFEST_TTL`. Signed pointers expire
    /// exactly at the deadline and tolerate 60s of forward clock skew.
    /// Legacy unsigned records retain [`MAX_RECORD_CLOCK_SKEW_SECS`] in
    /// both directions for boot clients without a synchronized clock.
    pub fn check_fresh_at(&self, now: DateTime<Utc>) -> Result<(), RecordRejection> {
        if self.ttl_secs == 0 || self.ttl_secs > MAX_MANIFEST_TTL {
            return Err(RecordRejection::TtlOutOfRange {
                ttl_secs: self.ttl_secs,
            });
        }
        let created = DateTime::parse_from_rfc3339(&self.created_at)
            .map_err(|_| RecordRejection::BadTimestamp)?
            .with_timezone(&Utc);
        let age = now.signed_duration_since(created).num_seconds();
        // Signed pointers have a hard expiration. Keep the legacy RTC
        // allowance only for peers that publish unsigned records.
        if self.signature.is_some() {
            if age < -60 {
                return Err(RecordRejection::FromFuture { secs: -age });
            }
            if age >= self.ttl_secs as i64 {
                return Err(RecordRejection::Expired {
                    secs: age - self.ttl_secs as i64,
                });
            }
            return Ok(());
        }
        let skew = MAX_RECORD_CLOCK_SKEW_SECS as i64;
        if age < -skew {
            return Err(RecordRejection::FromFuture { secs: -age });
        }
        let limit = self.ttl_secs as i64 + skew;
        if age > limit {
            return Err(RecordRejection::Expired { secs: age - limit });
        }
        Ok(())
    }

    /// True unless the record is fresh now (see [`Self::check_fresh_at`]).
    /// A record dated in the future, within the allowed clock skew, is not
    /// expired.
    pub fn is_expired(&self) -> bool {
        self.check_fresh_at(Utc::now()).is_err()
    }
}

/// Full SHA-256 fingerprint of the raw Ed25519 public key.
pub fn key_fingerprint(public_key: &[u8; 32]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(public_key)))
}

/// Domain-separated unsigned JSON. Sort explicitly even when another
/// workspace member enables serde_json's preserve_order feature.
pub fn canonical_signed_bytes(domain: &[u8], value: &impl Serialize) -> Result<Vec<u8>> {
    let mut value = serde_json::to_value(value)?;
    value
        .as_object_mut()
        .context("Expected a signed object")?
        .remove("signature");
    value.sort_all_objects();
    let mut bytes = domain.to_vec();
    serde_json::to_writer(&mut bytes, &value)?;
    Ok(bytes)
}

const MANIFEST_DOMAIN: &[u8] = b"phase-dht-manifest-v1\n";

// DHT v1 specifies the literal sha256:<pub_hex> wire identifier. Always
// derive it from the pinned public key, never use a record as a trust anchor.
fn publisher_keyid(public_key: &[u8; 32]) -> String {
    format!("sha256:{}", hex::encode(public_key))
}

/// The caller supplies an Ed25519 signer returning standard Base64. The
/// provider retains its private key and can re-sign on every TTL refresh.
pub fn sign_manifest_record(
    record: &mut ManifestRecord,
    public_key: &[u8; 32],
    sign: impl FnOnce(&[u8]) -> String,
) -> Result<()> {
    record.publisher_keyid = Some(publisher_keyid(public_key));
    record.signature = Some(sign(&canonical_signed_bytes(MANIFEST_DOMAIN, record)?));
    Ok(())
}

/// Bind the key ID and all pointer fields before passing the exact signed
/// bytes and Base64 signature to the caller's strict Ed25519 verifier.
pub fn verify_manifest_record_signature(
    record: &ManifestRecord,
    public_key: &[u8; 32],
    verify_strict: impl FnOnce(&[u8], &str) -> Result<()>,
) -> Result<()> {
    let signature = record.signature.as_deref().context("Unsigned DHT record")?;
    ensure!(
        record.publisher_keyid.as_deref() == Some(&publisher_keyid(public_key)),
        "DHT publisher key mismatch"
    );
    verify_strict(&canonical_signed_bytes(MANIFEST_DOMAIN, record)?, signature)
}

/// Check a tagged SHA-256 digest before publishing or accepting a record.
pub fn valid_digest(text: &str) -> bool {
    text.strip_prefix("sha256:")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Canonical spelling of an architecture in DHT keys. Phase Boot calls
/// 64-bit ARM `arm64`, while Rust and `uname -m` on Linux say `aarch64`.
pub fn canonical_arch(arch: &str) -> &str {
    match arch {
        "aarch64" => "arm64",
        other => other,
    }
}

/// Require a channel or architecture label that is safe inside a DHT key:
/// 1 to [`MAX_DHT_LABEL_BYTES`] bytes of lowercase ASCII letters, digits,
/// `_` or `-`, starting with a letter or digit.
pub fn validate_dht_label(kind: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= MAX_DHT_LABEL_BYTES
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !valid {
        bail!(
            "{kind} must be 1-{MAX_DHT_LABEL_BYTES} lowercase letters, digits, '_' or '-' \
             (got {:?})",
            clip(value)
        );
    }
    Ok(())
}

/// A manifest pointer decoded from a `/phase/<channel>/<arch>/manifest` value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "Keep the public Record(ManifestRecord) API and avoid a heap allocation for each decoded pointer"
)]
pub enum DiscoveredManifest {
    /// A JSON [`ManifestRecord`], as published by `plasmd serve`.
    Record(ManifestRecord),
    /// A legacy record whose whole value is the manifest URL. It carries no
    /// channel, architecture or timestamp, so only the URL can be checked.
    PlainUrl(String),
}

impl DiscoveredManifest {
    /// The manifest URL the record points at.
    pub fn manifest_url(&self) -> &str {
        match self {
            Self::Record(record) => &record.manifest_url,
            Self::PlainUrl(url) => url,
        }
    }

    /// Short name of the record format, for logs and JSON output.
    pub fn format_name(&self) -> &'static str {
        match self {
            Self::Record(_) => "manifest_record",
            Self::PlainUrl(_) => "plain_url",
        }
    }
}

/// Why a DHT value was not accepted as a manifest pointer. Values from the
/// record are clipped before they are echoed, so a hostile record cannot
/// flood a log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordRejection {
    #[error("record is empty")]
    Empty,
    #[error("record is larger than {MAX_MANIFEST_RECORD_BYTES} bytes")]
    TooLarge,
    #[error("record is not UTF-8")]
    NotUtf8,
    #[error("malformed manifest record JSON ({0})")]
    Malformed(String),
    #[error("record is for channel {found:?}, expected {expected:?}")]
    ChannelMismatch { expected: String, found: String },
    #[error("record is for architecture {found:?}, expected {expected:?}")]
    ArchMismatch { expected: String, found: String },
    #[error(
        "manifest URL is empty, longer than {MAX_MANIFEST_URL_BYTES} bytes, \
         or contains whitespace or control characters"
    )]
    BadUrlText,
    #[error("record created_at is not an RFC 3339 timestamp")]
    BadTimestamp,
    #[error("record TTL {ttl_secs}s is outside 1..={MAX_MANIFEST_TTL}s")]
    TtlOutOfRange { ttl_secs: u64 },
    #[error("record is dated {secs}s in the future")]
    FromFuture { secs: i64 },
    #[error("record expired {secs}s ago (TTL plus clock-skew allowance)")]
    Expired { secs: i64 },
}

/// Decode one value found under `/phase/<channel>/<arch>/manifest`.
///
/// A value whose first non-blank character is `{` must be a complete JSON
/// [`ManifestRecord`] for `expected_channel` and `expected_arch` (with
/// `arm64` and `aarch64` treated as one architecture) that is fresh at `now`.
/// Any other value is a legacy plain-URL record. Either way the URL must be
/// plain text without whitespace or control characters.
///
/// The URL's scheme and host are not checked here: transport policy (HTTPS
/// only on the Internet, HTTP only for a local provider) belongs to the
/// caller, which must apply it to both formats.
pub fn decode_manifest_record(
    bytes: &[u8],
    expected_channel: &str,
    expected_arch: &str,
    now: DateTime<Utc>,
) -> Result<DiscoveredManifest, RecordRejection> {
    if bytes.is_empty() {
        return Err(RecordRejection::Empty);
    }
    if bytes.len() > MAX_MANIFEST_RECORD_BYTES {
        return Err(RecordRejection::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| RecordRejection::NotUtf8)?;
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return Err(RecordRejection::Empty);
    }
    if !text.starts_with('{') {
        check_url_text(text)?;
        return Ok(DiscoveredManifest::PlainUrl(text.to_string()));
    }

    let record: ManifestRecord = serde_json::from_str(text).map_err(|error| {
        RecordRejection::Malformed(format!(
            "{:?} error at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        ))
    })?;
    if record.channel != expected_channel {
        return Err(RecordRejection::ChannelMismatch {
            expected: clip(expected_channel),
            found: clip(&record.channel),
        });
    }
    if canonical_arch(&record.arch) != canonical_arch(expected_arch) {
        return Err(RecordRejection::ArchMismatch {
            expected: clip(expected_arch),
            found: clip(&record.arch),
        });
    }
    check_url_text(&record.manifest_url)?;
    if record
        .manifest_sha256
        .iter()
        .chain(&record.publisher_keyid)
        .any(|s| !valid_digest(s))
    {
        return Err(RecordRejection::Malformed("invalid SHA-256 field".into()));
    }
    // Never silently discard extra, unauthenticated fields in a signed record.
    if record.signature.is_some()
        && serde_json::from_str::<serde_json::Value>(text).ok()
            != serde_json::to_value(&record).ok()
    {
        return Err(RecordRejection::Malformed(
            "unexpected signed fields".into(),
        ));
    }
    record.check_fresh_at(now)?;
    Ok(DiscoveredManifest::Record(record))
}

fn check_url_text(url: &str) -> Result<(), RecordRejection> {
    if url.is_empty()
        || url.len() > MAX_MANIFEST_URL_BYTES
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(RecordRejection::BadUrlText);
    }
    Ok(())
}

/// First [`MAX_DHT_LABEL_BYTES`] characters of an untrusted string.
fn clip(value: &str) -> String {
    let mut clipped: String = value.chars().take(MAX_DHT_LABEL_BYTES).collect();
    if clipped.len() < value.len() {
        clipped.push('…');
    }
    clipped
}

/// DHT key for a content-addressed blob.
///
/// Format: `/phase/blob/<sha256_hex>`. Independent of channel/arch — used by
/// any workload that wants to announce "I have this exact blob and you can
/// pull it from me".
pub fn blob_dht_key(blob_id_hex: &str) -> RecordKey {
    let key_str = format!("/phase/blob/{}", blob_id_hex);
    RecordKey::new(&key_str.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_record_new() {
        let record = ManifestRecord::new(
            "stable".to_string(),
            "arm64".to_string(),
            "192.168.1.100:8080".to_string(),
            "0.1.0".to_string(),
        );

        assert_eq!(record.channel, "stable");
        assert_eq!(record.arch, "arm64");
        assert_eq!(
            record.manifest_url,
            "http://192.168.1.100:8080/stable/arm64/manifest.json"
        );
        assert_eq!(record.ttl_secs, DEFAULT_MANIFEST_TTL);
    }

    #[test]
    fn test_dht_key_format() {
        let key = ManifestRecord::dht_key("stable", "arm64");
        let key_str = String::from_utf8_lossy(key.as_ref());
        assert!(key_str.contains("/phase/stable/arm64/manifest"));
    }

    #[test]
    fn test_serialization_roundtrip() {
        let record = ManifestRecord::new(
            "testing".to_string(),
            "x86_64".to_string(),
            "10.0.0.1:9000".to_string(),
            "0.2.0".to_string(),
        );

        let bytes = record.to_bytes().unwrap();
        let restored = ManifestRecord::from_bytes(&bytes).unwrap();

        assert_eq!(restored.channel, record.channel);
        assert_eq!(restored.arch, record.arch);
        assert_eq!(restored.http_addr, record.http_addr);
    }

    #[test]
    fn test_not_expired_initially() {
        let record = ManifestRecord::new(
            "stable".to_string(),
            "arm64".to_string(),
            "localhost:8080".to_string(),
            "0.1.0".to_string(),
        );

        assert!(!record.is_expired());
    }

    fn record_at(created_at: DateTime<Utc>, ttl_secs: u64) -> ManifestRecord {
        ManifestRecord {
            channel: "stable".to_string(),
            arch: "x86_64".to_string(),
            manifest_url: "https://boot.example.org/stable/x86_64/boot.json".to_string(),
            http_addr: "boot.example.org:443".to_string(),
            manifest_version: "0.1.0".to_string(),
            created_at: created_at.to_rfc3339(),
            ttl_secs,
            manifest_sha256: None,
            min_generation: None,
            publisher_keyid: None,
            signature: None,
        }
    }

    fn decode(bytes: &[u8]) -> Result<DiscoveredManifest, RecordRejection> {
        decode_manifest_record(bytes, "stable", "x86_64", Utc::now())
    }

    #[test]
    fn signed_fields_are_canonical_and_expire_without_legacy_grace() {
        use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
        let now = Utc::now();
        let mut record = record_at(now, 60);
        let unsigned = record.to_bytes().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&unsigned)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            7
        );
        let rng = ring::rand::SystemRandom::new();
        let key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let public: &[u8; 32] = key.public_key().as_ref().try_into().unwrap();
        // Exercise the signing hooks independently of the CLI's Base64 codec.
        let check = |pointer: &ManifestRecord| {
            verify_manifest_record_signature(pointer, public, |message, encoded| {
                UnparsedPublicKey::new(&ED25519, public)
                    .verify(message, &hex::decode(encoded)?)
                    .map_err(|_| anyhow::anyhow!("Invalid signature"))
            })
        };
        assert!(check(&record).is_err());
        record.min_generation = Some(5);
        record.manifest_sha256 = Some(format!("sha256:{}", "a".repeat(64)));
        sign_manifest_record(&mut record, public, |bytes| {
            assert!(bytes.starts_with(b"phase-dht-manifest-v1\n{\"arch\":"));
            assert!(!String::from_utf8_lossy(bytes).contains("\"signature\""));
            hex::encode(key.sign(bytes))
        })
        .unwrap();
        check(&record).unwrap();
        assert_eq!(
            record.publisher_keyid,
            Some(format!("sha256:{}", hex::encode(public)))
        );
        let bytes = record.to_bytes().unwrap();
        assert!(decode(&bytes).is_ok());
        assert!(decode_manifest_record(
            &bytes,
            "stable",
            "x86_64",
            now + chrono::Duration::seconds(60)
        )
        .is_err());
        let mut changed = serde_json::to_value(&record).unwrap();
        changed["extra"] = true.into();
        assert!(decode(&serde_json::to_vec(&changed).unwrap()).is_err());
        record.min_generation = Some(4);
        assert!(check(&record).is_err());
        record.manifest_sha256 = Some("bad".into());
        assert!(decode(&record.to_bytes().unwrap()).is_err());
    }

    #[test]
    fn arm64_and_aarch64_share_one_dht_key() {
        assert_eq!(
            ManifestRecord::dht_key("stable", "aarch64"),
            ManifestRecord::dht_key("stable", "arm64")
        );
        assert_ne!(
            ManifestRecord::dht_key("stable", "x86_64"),
            ManifestRecord::dht_key("stable", "arm64")
        );
        assert_eq!(canonical_arch("aarch64"), "arm64");
        assert_eq!(canonical_arch("x86_64"), "x86_64");
    }

    #[test]
    fn dht_labels_are_restricted() {
        for ok in ["stable", "x86_64", "arm64", "dev-2", "0day"] {
            validate_dht_label("channel", ok).unwrap();
        }
        for bad in [
            "",
            "Stable",
            "a/b",
            "../x",
            "-x",
            "_x",
            "x y",
            "ü",
            &"x".repeat(33),
        ] {
            assert!(validate_dht_label("channel", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn decodes_a_published_json_record() {
        let record = ManifestRecord::for_manifest_url(
            "stable".to_string(),
            "x86_64".to_string(),
            "https://boot.example.org/stable/x86_64/boot.json".to_string(),
            "boot.example.org:443".to_string(),
            "0.1.0".to_string(),
        );
        let decoded = decode(&record.to_bytes().unwrap()).unwrap();
        assert_eq!(decoded, DiscoveredManifest::Record(record));
        assert_eq!(
            decoded.manifest_url(),
            "https://boot.example.org/stable/x86_64/boot.json"
        );
        assert_eq!(decoded.format_name(), "manifest_record");
    }

    #[test]
    fn aarch64_record_matches_an_arm64_lookup() {
        let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
        record.arch = "aarch64".to_string();
        let bytes = record.to_bytes().unwrap();
        assert!(decode_manifest_record(&bytes, "stable", "arm64", Utc::now()).is_ok());
        assert!(matches!(
            decode(&bytes),
            Err(RecordRejection::ArchMismatch { .. })
        ));
    }

    #[test]
    fn plain_url_records_stay_compatible() {
        let decoded = decode(b"  https://boot.example.org/manifest.json\n").unwrap();
        assert_eq!(
            decoded,
            DiscoveredManifest::PlainUrl("https://boot.example.org/manifest.json".to_string())
        );
        assert_eq!(decoded.format_name(), "plain_url");
        // Transport policy is the caller's: a plain http URL still decodes.
        assert!(decode(b"http://127.0.0.1:8080/stable/x86_64/manifest.json").is_ok());
    }

    #[test]
    fn rejects_mismatched_channel_and_arch() {
        let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
        record.channel = "testing".to_string();
        assert!(matches!(
            decode(&record.to_bytes().unwrap()),
            Err(RecordRejection::ChannelMismatch { .. })
        ));

        let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
        record.arch = "arm64".to_string();
        assert!(matches!(
            decode(&record.to_bytes().unwrap()),
            Err(RecordRejection::ArchMismatch { .. })
        ));
    }

    #[test]
    fn rejects_malformed_values() {
        assert_eq!(decode(b""), Err(RecordRejection::Empty));
        assert_eq!(decode(b" \n\t"), Err(RecordRejection::Empty));
        assert_eq!(decode(&[0xff, 0xfe]), Err(RecordRejection::NotUtf8));
        assert_eq!(
            decode(&vec![b'a'; MAX_MANIFEST_RECORD_BYTES + 1]),
            Err(RecordRejection::TooLarge)
        );
        for bad in [
            &b"{"[..],
            b"{\"channel\":\"stable\"}",
            b"{\"channel\":\"stable\",\"arch\":\"x86_64\",\"manifest_url\":7}",
            b"[\"https://boot.example.org/manifest.json\"]",
        ] {
            let result = decode(bad);
            // A leading '[' is not JSON object syntax, so it is read as URL text.
            if bad.starts_with(b"{") {
                assert!(
                    matches!(result, Err(RecordRejection::Malformed(_))),
                    "{result:?}"
                );
            } else {
                assert!(result.is_ok(), "{result:?}");
            }
        }
        for url in [
            "https://boot.example.org/a b",
            "https://boot.example.org/\u{7}",
            "https://boot.example.org/\u{2028}",
        ] {
            assert_eq!(decode(url.as_bytes()), Err(RecordRejection::BadUrlText));
            let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
            record.manifest_url = url.to_string();
            assert_eq!(
                decode(&record.to_bytes().unwrap()),
                Err(RecordRejection::BadUrlText)
            );
        }
        let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
        record.manifest_url = format!("https://boot.example.org/{}", "a".repeat(2048));
        assert_eq!(
            decode(&record.to_bytes().unwrap()),
            Err(RecordRejection::BadUrlText)
        );
    }

    #[test]
    fn rejects_stale_future_and_unbounded_records() {
        let now = Utc::now();
        let skew = MAX_RECORD_CLOCK_SKEW_SECS as i64;
        let expired = record_at(now - chrono::Duration::seconds(3600 + skew + 1), 3600);
        assert!(matches!(
            expired.check_fresh_at(now),
            Err(RecordRejection::Expired { secs: 1 })
        ));
        assert!(expired.is_expired());
        assert!(matches!(
            decode(&expired.to_bytes().unwrap()),
            Err(RecordRejection::Expired { .. })
        ));

        // A client whose RTC keeps local time is hours off either way and
        // still accepts a record published just now.
        for hours in [-14, -6, 0, 6, 14] {
            let shifted = now + chrono::Duration::hours(hours);
            let record = record_at(now, 3600);
            assert_eq!(record.check_fresh_at(shifted), Ok(()), "{hours}h");
        }
        let near_future = record_at(now + chrono::Duration::seconds(skew - 5), 3600);
        assert_eq!(near_future.check_fresh_at(now), Ok(()));
        assert!(!near_future.is_expired());
        let far_future = record_at(now + chrono::Duration::seconds(skew + 60), 3600);
        assert!(matches!(
            far_future.check_fresh_at(now),
            Err(RecordRejection::FromFuture { .. })
        ));

        for ttl_secs in [0, MAX_MANIFEST_TTL + 1, u64::MAX] {
            assert_eq!(
                record_at(now, ttl_secs).check_fresh_at(now),
                Err(RecordRejection::TtlOutOfRange { ttl_secs })
            );
        }
        let mut bogus = record_at(now, 3600);
        bogus.created_at = "yesterday".to_string();
        assert_eq!(
            bogus.check_fresh_at(now),
            Err(RecordRejection::BadTimestamp)
        );
    }

    #[test]
    fn rejection_messages_clip_hostile_values() {
        let mut record = record_at(Utc::now(), DEFAULT_MANIFEST_TTL);
        record.channel = "x".repeat(4000);
        let message = decode(&record.to_bytes().unwrap()).unwrap_err().to_string();
        assert!(message.len() < 200, "{message}");
    }

    #[test]
    fn test_blob_dht_key_format() {
        let key = blob_dht_key("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9");
        let key_str = String::from_utf8_lossy(key.as_ref());
        assert!(key_str.starts_with("/phase/blob/"));
        assert!(key_str.contains("b94d27b9"));
    }
}
