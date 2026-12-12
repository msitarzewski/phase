//! Phase Fetch - Boot artifact downloader with SHA256 verification
//!
//! Downloads boot artifacts (kernel, initramfs, rootfs) from verified manifests.
//! Used in initramfs to fetch artifacts after manifest verification.
//!
//! Usage:
//!   phase-fetch --manifest manifest.json --output /boot --artifact all
//!   phase-fetch --manifest manifest.json --output /boot --artifact kernel --retry 5

use anyhow::{anyhow, ensure, Context, Result};
use clap::Parser;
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
    #[arg(short, long, required_unless_present = "manifest_url")]
    manifest: Option<PathBuf>,

    /// Retrieve only an untrusted manifest to OUTPUT/manifest.json for phase-verify
    #[arg(long, conflicts_with_all = ["manifest", "artifact"])]
    manifest_url: Option<String>,

    /// Local mode only: restrict all requests to loopback or private LAN addresses,
    /// allowing HTTP as well as HTTPS. No external DNS, redirects or proxies.
    #[arg(long)]
    local_provider: bool,

    /// Output directory for artifacts
    #[arg(short, long)]
    output: PathBuf,

    /// Specific artifact to fetch (kernel, initramfs, rootfs, or all)
    #[arg(short, long, default_value = "all")]
    artifact: String,

    /// Retry count per artifact
    #[arg(short, long, default_value = "3")]
    retry: u32,

    /// Per-download timeout in seconds
    #[arg(short, long, default_value = "300")]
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
            .compact()
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve("localhost", ([127, 0, 0, 1], 0).into())
        .build()?;
    if let Some(url) = &args.manifest_url {
        let url = provider_url(url, args.local_provider)?;
        let response = client.get(url).send().context("Manifest request failed")?;
        ensure!(
            response.status().is_success(),
            "Manifest HTTP error: {}",
            response.status()
        );
        const MAX_MANIFEST: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        response.take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= MAX_MANIFEST,
            "Invalid manifest size"
        );
        fs::create_dir_all(&args.output)?;
        File::create_new(args.output.join("manifest.json"))?.write_all(&bytes)?;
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
    fs::create_dir_all(&args.output).context("Failed to create output directory")?;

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

fn normalize_hash(value: &str) -> Result<String> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected SHA-256 with 64 hexadecimal digits"
    );
    Ok(hex.to_ascii_lowercase())
}

fn provider_url(value: &str, local: bool) -> Result<Url> {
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
    let output_path = args.output.join(name);
    let hash_path = args.output.join(format!("{}.sha256", name));
    let retry_count = args.retry;
    let quiet = args.quiet;
    if !quiet {
        info!(
            "Fetching {} ({} bytes, hash: {})",
            name, artifact.size, hash
        );
    }

    // Try each URL with retry logic
    let mut last_error = None;

    for (url_idx, url) in artifact.urls.iter().enumerate() {
        let url = match provider_url(url, args.local_provider) {
            Ok(url) => url,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        for attempt in 0..retry_count {
            if !quiet && attempt > 0 {
                info!(
                    "  Retry {}/{} for URL {}",
                    attempt + 1,
                    retry_count,
                    url_idx + 1
                );
            }

            match download_and_verify(
                client,
                url.clone(),
                &hash,
                artifact.size,
                &output_path,
                quiet,
            ) {
                Ok(_) => {
                    // Write hash file
                    fs::write(&hash_path, &hash).context("Failed to write .sha256 file")?;

                    return Ok(DownloadResult {
                        artifact_name: name.to_string(),
                        size: artifact.size,
                        output_path,
                    });
                }
                Err(e) => {
                    last_error = Some(e);
                    if attempt < retry_count - 1 {
                        // Exponential backoff: 2^attempt seconds
                        let backoff_secs = 2_u64.pow(attempt.min(6));
                        if !quiet {
                            warn!("  Download failed, retrying in {} seconds...", backoff_secs);
                        }
                        std::thread::sleep(Duration::from_secs(backoff_secs));
                    }
                }
            }
        }

        // If we get here, all retries for this URL failed
        if !quiet && url_idx < artifact.urls.len() - 1 {
            warn!(
                "  All retries failed for URL {}, trying next URL",
                url_idx + 1
            );
        }
    }

    // All URLs exhausted
    Err(last_error.unwrap_or_else(|| anyhow!("All download attempts failed")))
}

/// Download file and verify hash
fn download_and_verify(
    client: &Client,
    url: Url,
    expected_hash: &str,
    expected_size: u64,
    output_path: &Path,
    quiet: bool,
) -> Result<()> {
    let mut response = client.get(url).send().context("HTTP request failed")?;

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
