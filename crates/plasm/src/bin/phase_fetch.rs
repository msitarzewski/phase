//! Phase Fetch - Boot artifact downloader with SHA256 verification
//!
//! Downloads boot artifacts (kernel, initramfs, rootfs) from verified manifests.
//! Used in initramfs to fetch artifacts after manifest verification.
//!
//! Usage:
//!   phase-fetch --manifest manifest.json --output /boot --artifact all
//!   phase-fetch --manifest manifest.json --output /boot --artifact kernel --retry 5

use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use clap::Parser;
use ed25519_dalek::{Signature, VerifyingKey};
use phase_artifact_server::dht::key_fingerprint;
use rand::{rngs::OsRng, RngCore};
use reqwest::{blocking::Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn, Level};
use tracing_subscriber::FmtSubscriber;

/// Phase Fetch - Boot artifact downloader
#[derive(Parser, Debug)]
#[command(name = "phase-fetch")]
#[command(about = "Download and verify Phase Boot artifacts")]
#[command(version)]
struct Args {
    /// Path to verified manifest JSON file
    #[arg(short, long, required_unless_present_any = ["manifest_url", "sync_time"])]
    manifest: Option<PathBuf>,

    /// Retrieve an untrusted manifest for phase-verify. Repeat in mirror order.
    #[arg(long, conflicts_with_all = ["manifest", "artifact"], value_name = "URL")]
    manifest_url: Vec<String>,

    /// Print verified Unix time from a signed time endpoint. Repeat for a quorum.
    #[arg(long, value_name = "URL", requires = "time_key", conflicts_with_all = ["manifest", "manifest_url", "artifact"])]
    sync_time: Vec<String>,

    /// Raw 32-byte Ed25519 public key for signed time. Repeatable.
    #[arg(long, value_name = "PATH", requires = "sync_time")]
    time_key: Vec<PathBuf>,

    /// Additional lower bound on acceptable signed UTC time.
    #[arg(long, requires = "sync_time")]
    min_epoch: Option<u64>,

    /// Local mode only: restrict all requests to loopback or private LAN addresses,
    /// allowing HTTP as well as HTTPS. No external DNS, redirects or proxies.
    #[arg(long)]
    local_provider: bool,

    /// Output directory for artifacts
    #[arg(short, long, required_unless_present = "sync_time")]
    output: Option<PathBuf>,

    /// Specific artifact to fetch (kernel, initramfs, rootfs, or all)
    #[arg(short, long, default_value = "all")]
    artifact: String,

    /// Retry count per artifact
    #[arg(short, long, default_value = "3")]
    retry: u32,

    /// Per-download timeout in seconds
    #[arg(short, long, default_value = "300", value_parser = clap::value_parser!(u64).range(1..=86400))]
    timeout: u64,

    /// Quiet mode (minimal output)
    #[arg(short, long)]
    quiet: bool,
}

/// Boot manifest structure (matching phase-verify)
#[derive(Debug, Deserialize, Serialize)]
struct Manifest {
    version: String,
    manifest_version: u64,
    channel: String,
    arch: String,
    artifacts: Artifacts,
}

#[derive(Debug, Deserialize, Serialize)]
struct Artifacts {
    kernel: Artifact,
    initramfs: Artifact,
    #[serde(default)]
    rootfs: Option<Artifact>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Artifact {
    hash: String,
    size: u64,
    urls: Vec<String>,
}

/// Download result
#[derive(Debug)]
struct DownloadResult {
    artifact_name: String,
    size: u64,
    output_path: PathBuf,
}

fn main() -> Result<()> {
    let args = Args::parse();

    // Initialize logging
    if !args.quiet {
        let subscriber = FmtSubscriber::builder()
            .with_max_level(Level::INFO)
            .with_target(false)
            .with_writer(std::io::stderr)
            .compact()
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .connect_timeout(Duration::from_secs(args.timeout.min(10)))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve("localhost", ([127, 0, 0, 1], 0).into())
        .build()?;
    if !args.sync_time.is_empty() {
        // Bootstrapping UTC when the hardware RTC is stale cannot rely on TLS
        // certificate dates (which depend on the broken clock). Authenticity
        // comes from the 128-bit client nonce + strict Ed25519 signature over
        // `phase-time-v1\n<epoch>\n<nonce>` from pinned time keys.
        let time_client = Client::builder()
            .timeout(Duration::from_secs(args.timeout.min(10)))
            .connect_timeout(Duration::from_secs(args.timeout.min(10)))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .resolve("localhost", ([127, 0, 0, 1], 0).into())
            .build()?;
        println!("{}", sync_time(&time_client, &args)?);
        return Ok(());
    }
    let output = args.output.as_deref().context("Missing output directory")?;
    if !args.manifest_url.is_empty() {
        let bytes = fetch_manifest(&client, &args)?;
        fs::create_dir_all(output)?;
        File::create_new(output.join("manifest.json"))?.write_all(&bytes)?;
        return Ok(());
    }

    let manifest_path = args.manifest.as_ref().context("Missing manifest")?;
    let manifest_content =
        fs::read_to_string(manifest_path).context("Failed to read manifest file")?;

    let manifest: Manifest =
        serde_json::from_str(&manifest_content).context("Failed to parse manifest JSON")?;

    if !args.quiet {
        info!(
            "Fetching artifacts from manifest v{} ({}/{})",
            manifest.manifest_version, manifest.channel, manifest.arch
        );
    }

    // Create output directory
    fs::create_dir_all(output).context("Failed to create output directory")?;

    // Determine which artifacts to fetch
    let artifacts_to_fetch = match args.artifact.to_lowercase().as_str() {
        "all" => vec!["kernel", "initramfs", "rootfs"],
        "kernel" => vec!["kernel"],
        "initramfs" => vec!["initramfs"],
        "rootfs" => vec!["rootfs"],
        other => {
            return Err(anyhow!(
                "Unknown artifact: {}. Use: kernel, initramfs, rootfs, or all",
                other
            ))
        }
    };

    // Fetch each artifact
    let mut results = Vec::new();

    for artifact_name in artifacts_to_fetch {
        let artifact = match artifact_name {
            "kernel" => Some(&manifest.artifacts.kernel),
            "initramfs" => Some(&manifest.artifacts.initramfs),
            "rootfs" => manifest.artifacts.rootfs.as_ref(),
            _ => None,
        };

        let Some(artifact) = artifact else {
            ensure!(
                args.artifact.eq_ignore_ascii_case("all"),
                "Requested artifact absent"
            );
            if !args.quiet {
                warn!(
                    "Artifact {} not present in manifest, skipping",
                    artifact_name
                );
            }
            continue;
        };

        let result = fetch_artifact(artifact_name, artifact, &client, &args)
            .with_context(|| format!("Failed to fetch {artifact_name}"))?;
        results.push(result);
    }

    // Summary
    if !args.quiet {
        info!("All artifacts fetched successfully:");
        for result in &results {
            info!(
                "  {} -> {} ({} bytes)",
                result.artifact_name,
                result.output_path.display(),
                result.size
            );
        }
    }

    Ok(())
}

fn bounded_get(client: &Client, url: Url, limit: u64, timeout: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(timeout))
        .send()
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "HTTP error: {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= limit,
        "Invalid response size"
    );
    Ok(bytes)
}

fn fetch_manifest(client: &Client, args: &Args) -> Result<Vec<u8>> {
    let mut last_error = anyhow!("No manifest URL");
    for raw in &args.manifest_url {
        let request = provider_url(raw, args.local_provider)
            .and_then(|url| bounded_get(client, url, 1024 * 1024, args.timeout.min(30)));
        match request {
            Ok(bytes) => {
                // Both boot formats have these fields. Skip JSON error
                // pages, but leave authentication of the bytes to phase-verify.
                if serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|doc| {
                    doc["manifest_version"].is_u64() && doc["artifacts"].is_object()
                }) {
                    return Ok(bytes);
                }
                last_error = anyhow!("Invalid manifest JSON");
            }
            Err(error) => last_error = anyhow!("Manifest {error}"),
        }
    }
    Err(last_error.context("All manifest mirrors failed"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedTime {
    version: String,
    utc_epoch: u64,
    nonce: String,
    keyid: String,
    signature: String,
}

fn verify_time(
    bytes: &[u8],
    nonce: &str,
    keys: &[VerifyingKey],
    floor: u64,
) -> Result<(String, u64)> {
    let reply: SignedTime = serde_json::from_slice(bytes)?;
    ensure!(
        reply.version == "1" && reply.nonce == nonce,
        "Invalid time version or nonce"
    );
    let epoch = reply.utc_epoch;
    ensure!(
        epoch >= floor.max(1_735_689_600),
        "Signed time below minimum"
    );
    let key = keys
        .iter()
        .find(|key| key_fingerprint(key.as_bytes()) == reply.keyid)
        .context("Untrusted time key")?;
    ensure!(!key.is_weak(), "Weak time key");
    let signature = Signature::from_slice(&BASE64.decode(reply.signature)?)?;
    key.verify_strict(
        format!("phase-time-v1\n{epoch}\n{nonce}").as_bytes(),
        &signature,
    )?;
    Ok((reply.keyid, epoch))
}

fn request_time(
    client: &Client,
    mut url: Url,
    keys: &[VerifyingKey],
    args: &Args,
) -> Result<(String, u64)> {
    let mut random = [0; 16];
    OsRng.try_fill_bytes(&mut random)?;
    let nonce = hex::encode(random);
    url.query_pairs_mut().append_pair("nonce", &nonce);
    let bytes = bounded_get(client, url, 4096, args.timeout.min(10))?;
    verify_time(&bytes, &nonce, keys, args.min_epoch.unwrap_or_default())
}

fn time_consensus(
    mut samples: Vec<(String, String, u64)>,
    requested: usize,
    require_distinct_keys: bool,
) -> Result<u64> {
    // Pick the lower median of the largest agreeing window, counting each
    // host (and each signing key when multiple region keys are pinned) once.
    samples.sort_unstable_by_key(|(_, _, epoch)| *epoch);
    let mut best = Vec::new();
    for (index, (_, _, start)) in samples.iter().enumerate() {
        let mut hosts = std::collections::HashSet::new();
        let mut keyids = std::collections::HashSet::new();
        let mut window = Vec::new();
        for (host, keyid, epoch) in &samples[index..] {
            if epoch - start > 60 {
                break;
            }
            if hosts.contains(host) || (require_distinct_keys && keyids.contains(keyid)) {
                continue;
            }
            hosts.insert(host);
            keyids.insert(keyid);
            window.push(*epoch);
        }
        if window.len() > best.len() {
            best = window;
        }
    }
    ensure!(
        best.len() >= requested.clamp(1, 2),
        "Insufficient distinct signed time sources agreeing within 60 seconds"
    );
    Ok(best[(best.len() - 1) / 2])
}

fn sync_time(client: &Client, args: &Args) -> Result<u64> {
    let mut keys = Vec::new();
    let mut unique_fps = std::collections::HashSet::new();
    for path in &args.time_key {
        let raw = fs::read(path)?;
        let key = VerifyingKey::from_bytes(raw.as_slice().try_into()?)?;
        ensure!(!key.is_weak(), "Weak time key");
        unique_fps.insert(key_fingerprint(key.as_bytes()));
        keys.push(key);
    }
    let require_distinct_keys = unique_fps.len() >= 2;
    let mut samples = Vec::new();
    for raw in &args.sync_time {
        let url = provider_url(raw, args.local_provider)?;
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "Expected a bare time endpoint"
        );
        let host = url
            .host_str()
            .context("Missing time host")?
            .trim_end_matches('.');
        let host = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(ip) => ip.to_canonical().to_string(),
            Err(_) => host.to_ascii_lowercase(),
        };
        if let Ok((keyid, epoch)) = request_time(client, url, &keys, args) {
            samples.push((host, keyid, epoch));
        }
    }
    time_consensus(samples, args.sync_time.len(), require_distinct_keys)
}

fn normalize_hash(value: &str) -> Result<String> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected SHA-256 with 64 hexadecimal digits"
    );
    Ok(hex.to_ascii_lowercase())
}

fn provider_url(value: &str, local: bool) -> Result<Url> {
    ensure!(
        !value.contains('\\') && !value.chars().any(|c| c.is_control() || c.is_whitespace()),
        "Invalid provider URL"
    );
    let url = Url::parse(value)?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Provider credentials are forbidden"
    );
    ensure!(
        url.scheme() == "https" || (local && url.scheme() == "http"),
        "HTTPS required"
    );
    if local {
        let host = url.host_str().context("Missing provider host")?;
        let address = host.trim_matches(['[', ']']).parse::<IpAddr>();
        let allowed = match address {
            Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
            Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
            Err(_) => host == "localhost",
        };
        ensure!(
            allowed,
            "Local providers require a loopback or private LAN address"
        );
    }
    Ok(url)
}

/// Fetch a single artifact with retry logic
fn fetch_artifact(
    name: &str,
    artifact: &Artifact,
    client: &Client,
    args: &Args,
) -> Result<DownloadResult> {
    let hash = normalize_hash(&artifact.hash)?;
    ensure!(artifact.size > 0, "Empty boot artifact");
    let output = args.output.as_deref().context("Missing output directory")?;
    let output_path = output.join(name);
    let hash_path = output.join(format!("{}.sha256", name));
    let retry_count = args.retry;
    let quiet = args.quiet;
    if !quiet {
        info!(
            "Fetching {} ({} bytes, hash: {})",
            name, artifact.size, hash
        );
    }

    // Try every mirror before backing off. A corrupt or unreachable first
    // mirror must not consume the entire retry budget before failover.
    let mut last_error = None;
    let mut mirrors = Vec::new();
    for raw in &artifact.urls {
        match provider_url(raw, args.local_provider) {
            Ok(url) => mirrors.push(url),
            Err(error) => last_error = Some(error),
        }
    }
    ensure!(!mirrors.is_empty(), "No permitted artifact mirror");
    for attempt in 0..retry_count.max(1) {
        if attempt > 0 {
            let delay = 1_u64 << (attempt - 1).min(6);
            if !quiet {
                warn!("All mirrors failed, retrying in {delay} seconds");
            }
            std::thread::sleep(Duration::from_secs(delay));
        }
        for url in &mirrors {
            match download_and_verify(
                client
                    .get(url.clone())
                    .timeout(Duration::from_secs(args.timeout)),
                &hash,
                artifact.size,
                &output_path,
                quiet,
            ) {
                Ok(()) => {
                    fs::write(&hash_path, &hash).context("Failed to write .sha256 file")?;
                    return Ok(DownloadResult {
                        artifact_name: name.to_string(),
                        size: artifact.size,
                        output_path,
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }
    }

    // All URLs exhausted
    Err(last_error.unwrap_or_else(|| anyhow!("All download attempts failed")))
}

/// Download file and verify hash
fn download_and_verify(
    request: reqwest::blocking::RequestBuilder,
    expected_hash: &str,
    expected_size: u64,
    output_path: &Path,
    quiet: bool,
) -> Result<()> {
    let mut response = request
        .send()
        .map_err(reqwest::Error::without_url)
        .context("HTTP request failed")?;

    if !response.status().is_success() {
        return Err(anyhow!("HTTP error: {}", response.status()));
    }

    // Check Content-Length if available
    if let Some(content_length) = response.content_length() {
        if content_length != expected_size {
            return Err(anyhow!(
                "Size mismatch: expected {} bytes, server reports {} bytes",
                expected_size,
                content_length
            ));
        }
    }

    // Download with progress indication
    let temp_path = output_path.with_extension("tmp");
    let mut file = File::create_new(&temp_path).context("Failed to create temporary file")?;
    let result = copy_verified(
        &mut response,
        &mut file,
        expected_hash,
        expected_size,
        quiet,
    );
    drop(file);
    if let Err(error) = result {
        fs::remove_file(&temp_path)?;
        return Err(error);
    }
    fs::rename(&temp_path, output_path).context("Failed to move file to final location")
}

fn copy_verified(
    response: &mut impl Read,
    file: &mut impl Write,
    expected_hash: &str,
    expected_size: u64,
    quiet: bool,
) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut total_bytes = 0u64;
    let mut buffer = [0u8; 8192];

    loop {
        let bytes_read = response
            .read(&mut buffer)
            .context("Failed to read response")?;

        if bytes_read == 0 {
            break;
        }

        ensure!(
            (bytes_read as u64) <= expected_size - total_bytes,
            "Artifact larger than signed size"
        );
        file.write_all(&buffer[..bytes_read])
            .context("Failed to write to file")?;
        hasher.update(&buffer[..bytes_read]);
        total_bytes += bytes_read as u64;

        // Progress indicator (every 10 MB)
        if !quiet && total_bytes.is_multiple_of(10 * 1024 * 1024) {
            info!("  Downloaded {} MB...", total_bytes / (1024 * 1024));
        }
    }

    file.flush().context("Failed to flush file")?;

    // Verify size
    if total_bytes != expected_size {
        return Err(anyhow!(
            "Size mismatch: expected {} bytes, downloaded {} bytes",
            expected_size,
            total_bytes
        ));
    }

    // Verify hash
    let computed_hash = hex::encode(hasher.finalize());
    if computed_hash != expected_hash {
        return Err(anyhow!(
            "Hash mismatch: expected {}, computed {}",
            expected_hash,
            computed_hash
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_time_binds_exact_nonce_epoch_and_pinned_key() {
        use ed25519_dalek::{Signer, SigningKey};
        let signer = SigningKey::from_bytes(&rand::random());
        let keys = [signer.verifying_key()];
        let nonce = "ab".repeat(16);
        let signed = |epoch: u64| {
            let message = format!("phase-time-v1\n{epoch}\n{nonce}");
            serde_json::json!({
                "version":"1", "nonce":nonce, "utc_epoch":epoch,
                "keyid":key_fingerprint(keys[0].as_bytes()),
                "signature":BASE64.encode(signer.sign(message.as_bytes()).to_bytes())
            })
        };
        let epoch = 1_735_689_600;
        let bytes = serde_json::to_vec(&signed(epoch)).unwrap();
        assert_eq!(verify_time(&bytes, &nonce, &keys, epoch).unwrap().1, epoch);
        assert!(verify_time(&bytes, &"cd".repeat(16), &keys, 0).is_err());
        assert!(verify_time(&bytes, &nonce, &keys, epoch + 1).is_err());
        assert!(verify_time(
            &serde_json::to_vec(&signed(epoch - 1)).unwrap(),
            &nonce,
            &keys,
            0
        )
        .is_err());
        assert!(verify_time(&bytes, &nonce, &[], 0).is_err());
        let mut changed = signed(epoch);
        changed["utc_epoch"] = (epoch + 1).into();
        assert!(verify_time(&serde_json::to_vec(&changed).unwrap(), &nonce, &keys, 0).is_err());
    }

    #[test]
    fn time_quorum_requires_two_distinct_hosts_within_sixty_seconds() {
        let a = ("a.example".to_owned(), "k1".to_owned(), 500);
        let b = ("b.example".to_owned(), "k2".to_owned(), 560);
        assert_eq!(time_consensus(vec![a.clone()], 1, false).unwrap(), 500);
        assert!(time_consensus(vec![a.clone()], 2, false).is_err());
        assert!(time_consensus(vec![a.clone(), a.clone()], 2, false).is_err());
        assert!(time_consensus(
            vec![a.clone(), ("b.example".into(), "k2".into(), 561)],
            2,
            false
        )
        .is_err());
        assert_eq!(
            time_consensus(vec![b.clone(), a.clone()], 2, true).unwrap(),
            500
        );
        // With two pinned region keys, two hosts sharing one key cannot form a 2-of-2 quorum.
        assert!(time_consensus(
            vec![a.clone(), ("b.example".into(), "k1".into(), 510)],
            2,
            true
        )
        .is_err());
        assert_eq!(
            time_consensus(
                vec![
                    b,
                    a,
                    ("c.example".into(), "k3".into(), 530),
                    ("d.example".into(), "k4".into(), 900)
                ],
                4,
                true
            )
            .unwrap(),
            530
        );
    }

    #[test]
    fn time_mode_has_no_output_directory_and_requires_pinned_keys() {
        assert!(
            Args::try_parse_from(["phase-fetch", "--sync-time", "https://time.example/"]).is_err()
        );
        let args = Args::try_parse_from([
            "phase-fetch",
            "--sync-time",
            "https://time.example/",
            "--time-key",
            "clock.pub",
            "--min-epoch",
            "1800000000",
        ])
        .unwrap();
        assert!(args.output.is_none());
        assert_eq!(args.min_epoch, Some(1_800_000_000));
    }

    #[test]
    fn bare_and_prefixed_hashes_have_one_representation() {
        let hash = "ab".repeat(32);
        assert_eq!(normalize_hash(&hash.to_uppercase()).unwrap(), hash);
        assert_eq!(normalize_hash(&format!("sha256:{hash}")).unwrap(), hash);
    }

    #[test]
    fn short_non_ascii_and_malformed_hashes_return_errors() {
        for invalid in [
            "",
            "abc",
            "sha256:abcd",
            &"x".repeat(64),
            &"a".repeat(65),
            &"ü".repeat(32),
            &format!("sha512:{}", "1".repeat(64)),
        ] {
            assert!(normalize_hash(invalid).is_err());
        }
    }

    #[test]
    fn verifies_exact_bytes() {
        let mut output = Vec::new();
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        copy_verified(&mut &b"abc"[..], &mut output, hash, 3, true).unwrap();
        assert_eq!(output, b"abc");
    }

    #[test]
    fn rejects_changed_bytes_and_wrong_sizes() {
        let hash = hex::encode(Sha256::digest(b"abc"));
        for size in [2, 3, 4] {
            assert!(copy_verified(&mut &b"abd"[..], &mut Vec::new(), &hash, size, true).is_err());
        }
    }

    #[test]
    fn https_is_default_and_lan_is_explicit() {
        assert!(provider_url("https://example.org/linux", false).is_ok());
        for local in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://[::1]",
            "http://10.0.2.2",
            "http://172.31.255.2",
            "http://192.168.1.2",
            "http://[fd00::1]",
        ] {
            assert!(provider_url(local, false).is_err());
            assert!(provider_url(local, true).is_ok(), "{local}");
        }
        for url in [
            "http://example.org",
            "http://172.32.0.1",
            "http://localhost.example",
            "http://127.0.0.1@public.example",
            "http://[::ffff:8.8.8.8]",
            "file:///etc/passwd",
            "ftp://localhost",
            "http://192.168.1.2.example",
        ] {
            assert!(provider_url(url, false).is_err());
            assert!(provider_url(url, true).is_err());
        }
        assert!(provider_url("https://example.org", true).is_err());
    }
}
