// SPDX-License-Identifier: AGPL-3.0-or-later

//! Cross-platform, fail-closed SHA-256-verified self-updater for `lucidd`.
//!
//! Works across macOS (`aarch64-apple-darwin`), Linux (`x86_64` and `aarch64`),
//! and Windows (`x86_64-pc-windows-msvc`). Every update resolves a published
//! GitHub Release tag, downloads `SHA256SUMS.txt`, enforces an exact single
//! checksum match for the target archive, rejects unsafe archive paths before
//! extraction, smoke-tests the staged binary (`--help`), and replaces the
//! running executable atomically (using a `.old` rename dance on Windows).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_RELEASE_REPO: &str = "msitarzewski/phase";
pub const CURRENT_VERSION: &str = match option_env!("LUCID_RELEASE_TAG") {
    Some(tag) => tag,
    None => env!("CARGO_PKG_VERSION"),
};

const MAX_RELEASE_META_BYTES: usize = 512 * 1024;
const MAX_SUMS_BYTES: usize = 128 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 150 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_tag: String,
    pub latest_version: String,
    pub update_available: bool,
    pub prerelease: bool,
    pub release_url: String,
    pub target: String,
    pub asset_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInstallResult {
    pub tag: String,
    pub asset_name: String,
    pub sha256: String,
    pub installed_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
}

/// Return the release target triple for this OS/architecture.
pub fn current_target_triple() -> Result<&'static str> {
    target_triple_for(std::env::consts::OS, std::env::consts::ARCH)
}

pub fn target_triple_for(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        _ => bail!("unsupported update target: {os}/{arch}"),
    }
}

pub fn validate_repo(repo: &str) -> Result<()> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some()
        || owner.is_empty()
        || name.is_empty()
        || matches!(owner, "." | "..")
        || matches!(name, "." | "..")
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        bail!("repository must be in OWNER/REPO form");
    }
    Ok(())
}

pub fn validate_tag(tag: &str) -> Result<()> {
    let mut chars = tag.chars();
    let Some(first) = chars.next() else {
        bail!("release tag cannot be empty");
    };
    if !first.is_ascii_alphanumeric()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("release tag contains unsupported characters: {tag:?}");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<(String, u64)>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = nums.next()?.parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let prerelease = pre.map(|p| {
        let digits_start = p
            .char_indices()
            .find(|(_, c)| c.is_ascii_digit())
            .map(|(i, _)| i)
            .unwrap_or(p.len());
        let prefix = p[..digits_start].to_ascii_lowercase();
        let num = p[digits_start..].parse::<u64>().unwrap_or(0);
        (prefix, num)
    });
    Some(ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// Compare two versions/tags. A stable release (`0.2.0`) is newer than a
/// prerelease of the same core version (`v0.2.0-rc12`); higher `rcN` beats
/// lower `rcN`; a stable release (`0.2.0`) is never considered older than a
/// prerelease of the same core version.
pub fn is_newer_release(current_version: &str, latest_tag: &str) -> bool {
    let Some(cur) = parse_version(current_version) else {
        return false;
    };
    let Some(lat) = parse_version(latest_tag) else {
        return false;
    };
    let cur_core = (cur.major, cur.minor, cur.patch);
    let lat_core = (lat.major, lat.minor, lat.patch);
    if lat_core != cur_core {
        return lat_core > cur_core;
    }
    match (&cur.prerelease, &lat.prerelease) {
        (Some(c), Some(l)) => l > c,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => false,
    }
}

/// Parse `SHA256SUMS.txt` into `(lowercase_sha256, plain_filename)` pairs.
pub fn parse_sha256sums(contents: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(rest) = parts.next() else { continue };
        if parts.next().is_some() {
            continue;
        }
        let filename = rest.strip_prefix('*').unwrap_or(rest);
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push((hash.to_ascii_lowercase(), filename.to_string()));
        }
    }
    out
}

/// Select the single verified `(filename, sha256)` entry matching `prefix` and
/// `suffix` from `SHA256SUMS.txt`, failing closed on ambiguity or unsafe paths.
pub fn select_verified_asset(sums: &str, prefix: &str, suffix: &str) -> Result<(String, String)> {
    let matches: Vec<(String, String)> = parse_sha256sums(sums)
        .into_iter()
        .filter(|(_, name)| name.starts_with(prefix) && name.ends_with(suffix))
        .collect();
    if matches.len() != 1 {
        bail!(
            "expected exactly one {prefix}*{suffix} entry in SHA256SUMS.txt; found {}",
            matches.len()
        );
    }
    let (sha256, filename) = &matches[0];
    if filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || Path::new(filename).file_name().and_then(|s| s.to_str()) != Some(filename.as_str())
    {
        bail!("unsafe archive filename in SHA256SUMS.txt: {filename:?}");
    }
    Ok((filename.clone(), sha256.clone()))
}

/// Reject absolute paths, traversal segments, drive prefixes, and NUL bytes in
/// archive listings before extraction.
pub fn validate_archive_entry(entry: &str) -> Result<()> {
    if entry.is_empty() || entry.contains('\0') {
        bail!("invalid archive entry");
    }
    let normalized = entry.replace('\\', "/");
    if normalized.starts_with('/') {
        bail!("archive contains absolute path: {entry:?}");
    }
    if normalized.len() >= 2 && normalized.as_bytes()[1] == b':' {
        bail!("archive contains drive-prefixed path: {entry:?}");
    }
    for segment in normalized.split('/') {
        if segment == ".." {
            bail!("archive contains path traversal: {entry:?}");
        }
    }
    Ok(())
}

fn is_allowed_update_host(host: &str) -> bool {
    matches!(
        host,
        "github.com"
            | "api.github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects during update download");
        }
        let url = attempt.url();
        let host = url.host_str().unwrap_or("");
        if url.scheme() != "https" || !is_allowed_update_host(host) {
            let origin = url.origin().ascii_serialization();
            return attempt.error(format!(
                "refusing update redirect to disallowed URL scheme/host: {origin}"
            ));
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(redirect)
        .user_agent("LUCID-Updater")
        .build()
        .context("build updater HTTP client")
}

fn is_prerelease_tag(tag: &str) -> bool {
    tag.contains('-')
}

fn select_release(
    releases: Vec<GitHubRelease>,
    include_prerelease: bool,
    repo: &str,
) -> Result<GitHubRelease> {
    let release = releases
        .into_iter()
        .find(|r| {
            !r.draft && (include_prerelease || (!r.prerelease && !is_prerelease_tag(&r.tag_name)))
        })
        .ok_or_else(|| {
            if include_prerelease {
                anyhow!("no published releases found for {repo}")
            } else {
                anyhow!(
                    "no published stable releases found for {repo} (pass --prerelease to include preview builds)"
                )
            }
        })?;
    validate_tag(&release.tag_name)?;
    Ok(release)
}

async fn resolve_release(
    repo: &str,
    requested_tag: Option<&str>,
    include_prerelease: bool,
) -> Result<GitHubRelease> {
    validate_repo(repo)?;
    let client = build_http_client(HTTP_TIMEOUT)?;
    if let Some(tag) = requested_tag.filter(|t| !t.trim().is_empty() && *t != "latest") {
        validate_tag(tag)?;
        let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .with_context(|| format!("fetch GitHub release {tag}"))?;
        if !resp.status().is_success() {
            bail!("GitHub release lookup failed with HTTP {}", resp.status());
        }
        let body = read_bounded_bytes(resp, MAX_RELEASE_META_BYTES).await?;
        let release: GitHubRelease =
            serde_json::from_slice(&body).context("parse GitHub release JSON")?;
        if release.draft {
            bail!("GitHub release {tag} is still a draft");
        }
        validate_tag(&release.tag_name)?;
        return Ok(release);
    }

    if !include_prerelease {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .context("fetch latest stable GitHub release")?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!(
                "no published stable releases found for {repo} (pass --prerelease to include preview builds)"
            );
        }
        if !resp.status().is_success() {
            bail!(
                "GitHub latest release lookup failed with HTTP {}",
                resp.status()
            );
        }
        let body = read_bounded_bytes(resp, MAX_RELEASE_META_BYTES).await?;
        let release: GitHubRelease =
            serde_json::from_slice(&body).context("parse GitHub latest release JSON")?;
        return select_release(vec![release], false, repo);
    }

    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetch latest GitHub releases")?;
    if !resp.status().is_success() {
        bail!("GitHub releases list failed with HTTP {}", resp.status());
    }
    let body = read_bounded_bytes(resp, MAX_RELEASE_META_BYTES).await?;
    let releases: Vec<GitHubRelease> =
        serde_json::from_slice(&body).context("parse GitHub releases list")?;
    select_release(releases, true, repo)
}

async fn read_bounded_bytes(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read HTTP response chunk")?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("HTTP response exceeded size limit ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Check GitHub Releases for a newer stable LUCID release for this platform.
pub async fn check_for_update(
    repo: &str,
    requested_tag: Option<&str>,
) -> Result<UpdateCheckResult> {
    check_for_update_with_channel(repo, requested_tag, false).await
}

/// Check GitHub Releases for a newer LUCID release for this platform,
/// optionally opting into prereleases.
pub async fn check_for_update_with_channel(
    repo: &str,
    requested_tag: Option<&str>,
    include_prerelease: bool,
) -> Result<UpdateCheckResult> {
    let target = current_target_triple()?;
    let release = resolve_release(repo, requested_tag, include_prerelease).await?;
    let archive_ext = if cfg!(windows) { ".zip" } else { ".tar.gz" };
    let expected_suffix = format!("-{target}{archive_ext}");
    let asset_name = release
        .assets
        .iter()
        .find(|a| a.name.starts_with("lucidd-") && a.name.ends_with(&expected_suffix))
        .map(|a| a.name.clone());
    let latest_version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name)
        .to_string();
    let update_available = is_newer_release(CURRENT_VERSION, &release.tag_name);
    let release_url = if release.html_url.starts_with("https://github.com/") {
        release.html_url
    } else {
        format!(
            "https://github.com/{repo}/releases/tag/{}",
            release.tag_name
        )
    };
    Ok(UpdateCheckResult {
        current_version: CURRENT_VERSION.to_string(),
        latest_tag: release.tag_name,
        latest_version,
        update_available,
        prerelease: release.prerelease,
        release_url,
        target: target.to_string(),
        asset_name,
    })
}

/// Download a release asset verified against `SHA256SUMS.txt` into `dest_dir`.
/// Returns `(asset_path, asset_name, verified_sha256)`.
pub async fn download_verified_asset(
    repo: &str,
    tag: &str,
    prefix: &str,
    suffix: &str,
    dest_dir: &Path,
) -> Result<(PathBuf, String, String)> {
    validate_repo(repo)?;
    validate_tag(tag)?;
    let base_url = format!("https://github.com/{repo}/releases/download/{tag}");
    let client = build_http_client(DOWNLOAD_TIMEOUT)?;

    let sums_resp = client
        .get(format!("{base_url}/SHA256SUMS.txt"))
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .context("download SHA256SUMS.txt")?;
    if !sums_resp.status().is_success() {
        bail!(
            "failed to download SHA256SUMS.txt: HTTP {}",
            sums_resp.status()
        );
    }
    let sums_bytes = read_bounded_bytes(sums_resp, MAX_SUMS_BYTES).await?;
    let sums_text = String::from_utf8(sums_bytes).context("SHA256SUMS.txt is not valid UTF-8")?;
    let (asset_name, expected_sha256) = select_verified_asset(&sums_text, prefix, suffix)?;

    let asset_resp = client
        .get(format!("{base_url}/{asset_name}"))
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .with_context(|| format!("download {asset_name}"))?;
    if !asset_resp.status().is_success() {
        bail!(
            "failed to download {asset_name}: HTTP {}",
            asset_resp.status()
        );
    }

    fs::create_dir_all(dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    let dest_path = dest_dir.join(&asset_name);
    let mut file =
        fs::File::create(&dest_path).with_context(|| format!("create {}", dest_path.display()))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut stream = asset_resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("stream update archive chunk")?;
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_ARCHIVE_BYTES {
            drop(file);
            let _ = fs::remove_file(&dest_path);
            bail!("update archive exceeded {MAX_ARCHIVE_BYTES} byte cap");
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .with_context(|| format!("write {}", dest_path.display()))?;
    }
    file.sync_all().ok();
    drop(file);

    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(&dest_path);
        bail!("SHA-256 mismatch for {asset_name}: expected {expected_sha256}, got {actual_sha256}");
    }
    Ok((dest_path, asset_name, actual_sha256))
}

/// Download, SHA-256 verify, extract, verify platform signature, smoke-test,
/// and atomically install the latest stable (or requested) `lucidd` CLI binary.
pub async fn install_cli_update(
    repo: &str,
    requested_tag: Option<&str>,
    target_exe: Option<&Path>,
) -> Result<UpdateInstallResult> {
    install_cli_update_with_channel(repo, requested_tag, target_exe, false).await
}

/// Download, SHA-256 verify, extract, verify platform signature, smoke-test,
/// and atomically install `lucidd`, optionally opting into prereleases.
pub async fn install_cli_update_with_channel(
    repo: &str,
    requested_tag: Option<&str>,
    target_exe: Option<&Path>,
    include_prerelease: bool,
) -> Result<UpdateInstallResult> {
    let target = current_target_triple()?;
    let release = resolve_release(repo, requested_tag, include_prerelease).await?;
    let tag = release.tag_name;
    let archive_ext = if cfg!(windows) { ".zip" } else { ".tar.gz" };
    let suffix = format!("-{target}{archive_ext}");

    let install_dest = match target_exe {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe().context("resolve current lucidd executable path")?,
    };
    let install_parent = install_dest
        .parent()
        .ok_or_else(|| anyhow!("executable path has no parent directory"))?;

    let temp_dir = std::env::temp_dir().join(format!(
        "lucidd-update-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    create_private_dir(&temp_dir).context("create update staging directory")?;
    let result = async {
        let (archive_path, asset_name, sha256) =
            download_verified_asset(repo, &tag, "lucidd-", &suffix, &temp_dir).await?;
        let unpack_dir = temp_dir.join("unpack");
        fs::create_dir_all(&unpack_dir).context("create unpack directory")?;
        extract_verified_archive(&archive_path, &unpack_dir)?;

        let bin_name = if cfg!(windows) {
            "lucidd.exe"
        } else {
            "lucidd"
        };
        let staged_bin = find_single_file(&unpack_dir, bin_name)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o755))
                .context("set executable permissions on staged lucidd")?;
        }

        // Verify platform publisher signature before executing the staged binary.
        verify_staged_binary_signature(&staged_bin)?;

        // Smoke test the staged binary before touching the live executable.
        let mut smoke_cmd = Command::new(&staged_bin);
        hide_windows_console(&mut smoke_cmd);
        let status = smoke_cmd
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("smoke-test staged lucidd binary")?;
        if !status.success() {
            bail!("staged lucidd binary failed smoke test ({status})");
        }

        replace_executable(&staged_bin, &install_dest, install_parent)?;
        Ok(UpdateInstallResult {
            tag: tag.clone(),
            asset_name,
            sha256,
            installed_path: install_dest.clone(),
        })
    }
    .await;

    let _ = fs::remove_dir_all(&temp_dir);
    result
}

#[cfg(target_os = "macos")]
const LUCID_APPLE_TEAM_ID: &str = "7JQGQ7CRH8";

#[cfg(windows)]
fn verify_staged_binary_signature(staged_bin: &Path) -> Result<()> {
    if std::env::var("LUCID_UPDATE_ALLOW_UNSIGNED").ok().as_deref() == Some("1") {
        return Ok(());
    }
    let ps_script = r#"
$ErrorActionPreference = 'Stop'
$file = $env:LUCID_STAGED_BIN
$sig = Get-AuthenticodeSignature -LiteralPath $file
if ($sig.Status -ne 'Valid' -or $sig.SignatureType -ne 'Authenticode' -or $null -eq $sig.SignerCertificate -or $null -eq $sig.TimeStamperCertificate) {
    throw "Valid timestamped Authenticode signature required (status: $($sig.Status))"
}
$eku = $sig.SignerCertificate.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' }
if ($null -eq $eku -or '1.3.6.1.5.5.7.3.3' -notin $eku.EnhancedKeyUsages.Value -or '1.3.6.1.4.1.311.97.1.0' -notin $eku.EnhancedKeyUsages.Value) {
    throw 'Signer missing required Code Signing or Microsoft Artifact Signing EKU'
}
$chain = [Security.Cryptography.X509Certificates.X509Chain]::new()
$sha256 = [Security.Cryptography.SHA256]::Create()
$expectedPca = '3D29798CC5D3F0644A7E0DC9CB1CADE523EA5EC83B335109B605BFEAA7D5F5C1'
try {
    $chain.ChainPolicy.VerificationFlags = 'IgnoreNotTimeValid'
    $chain.ChainPolicy.RevocationMode = 'NoCheck'
    if (-not $chain.Build($sig.SignerCertificate)) {
        throw 'Failed to build Authenticode certificate chain'
    }
    $matched = $false
    for ($i = 1; $i -lt $chain.ChainElements.Count; $i++) {
        $fp = [BitConverter]::ToString($sha256.ComputeHash($chain.ChainElements[$i].Certificate.RawData)).Replace('-', '')
        if ($fp -ceq $expectedPca) { $matched = $true; break }
    }
    if (-not $matched) {
        throw 'Signer does not chain through Microsoft ID Verified Code Signing PCA 2021'
    }
    if (-not [string]::IsNullOrWhiteSpace($env:LUCID_EXPECTED_PUBLISHER)) {
        if ($sig.SignerCertificate.Subject -notlike "*$($env:LUCID_EXPECTED_PUBLISHER)*") {
            throw "Signer subject '$($sig.SignerCertificate.Subject)' does not match expected publisher"
        }
    }
} finally {
    $sha256.Dispose()
    $chain.Dispose()
}
"#;
    let powershell_path = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut cmd = Command::new(&powershell_path);
    hide_windows_console(&mut cmd);
    let out = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
        .env("LUCID_STAGED_BIN", staged_bin)
        .output()
        .with_context(|| {
            format!(
                "verify Windows Authenticode signature on staged lucidd.exe using {}",
                powershell_path.display()
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "staged lucidd.exe failed Windows Authenticode publisher verification: {}",
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_codesign_requirement() -> String {
    format!(
        r#"=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = "{LUCID_APPLE_TEAM_ID}""#
    )
}

#[cfg(target_os = "macos")]
fn verify_staged_binary_signature(staged_bin: &Path) -> Result<()> {
    if std::env::var("LUCID_UPDATE_ALLOW_UNSIGNED").ok().as_deref() == Some("1") {
        return Ok(());
    }
    let req = macos_codesign_requirement();
    let status = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "-R", &req])
        .arg(staged_bin)
        .status()
        .context("verify macOS Developer ID signature on staged lucidd")?;
    if !status.success() {
        bail!(
            "staged lucidd failed macOS Developer ID Team {LUCID_APPLE_TEAM_ID} signature verification"
        );
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn verify_staged_binary_signature(_staged_bin: &Path) -> Result<()> {
    Ok(())
}

fn find_tar_binary() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let sys_tar = PathBuf::from(r"C:\Windows\System32\tar.exe");
        if sys_tar.is_file() {
            return Ok(sys_tar);
        }
        Ok(PathBuf::from("tar.exe"))
    }
    #[cfg(not(windows))]
    {
        for candidate in ["/usr/bin/tar", "/bin/tar"] {
            let p = Path::new(candidate);
            if p.is_file() {
                return Ok(p.to_path_buf());
            }
        }
        bail!("system tar binary not found at /usr/bin/tar or /bin/tar")
    }
}

#[cfg(windows)]
fn hide_windows_console(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn hide_windows_console(cmd: &mut Command) -> &mut Command {
    cmd
}

fn extract_verified_archive(archive: &Path, dest_dir: &Path) -> Result<()> {
    let tar_bin = find_tar_binary()?;
    let is_zip = archive
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    let list_flag = if is_zip { "-tf" } else { "-tzf" };
    let mut list_cmd = Command::new(&tar_bin);
    hide_windows_console(&mut list_cmd);
    let list_out = list_cmd
        .arg(list_flag)
        .arg(archive)
        .output()
        .context("list update archive entries")?;
    if !list_out.status.success() {
        bail!("failed to inspect update archive ({})", list_out.status);
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    let mut entry_count = 0usize;
    for line in listing.lines() {
        let entry = line.trim();
        if entry.is_empty() {
            continue;
        }
        validate_archive_entry(entry)?;
        entry_count += 1;
        if entry_count > 1_024 {
            bail!("update archive has too many entries");
        }
    }
    if entry_count == 0 {
        bail!("update archive is empty");
    }

    let extract_flag = if is_zip { "-xf" } else { "-xzf" };
    let mut extract_cmd = Command::new(&tar_bin);
    hide_windows_console(&mut extract_cmd);
    let status = extract_cmd
        .arg(extract_flag)
        .arg(archive)
        .arg("-C")
        .arg(dest_dir)
        .status()
        .context("extract verified update archive")?;
    if !status.success() {
        bail!("archive extraction failed ({status})");
    }
    Ok(())
}

fn find_single_file(root: &Path, filename: &str) -> Result<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && path.file_name().and_then(|s| s.to_str()) == Some(filename)
            {
                found.push(path);
            }
        }
    }
    if found.len() != 1 {
        bail!(
            "expected exactly one {filename} in verified archive; found {}",
            found.len()
        );
    }
    Ok(found.remove(0))
}

fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn replace_executable(staged: &Path, dest: &Path, parent: &Path) -> Result<()> {
    if fs::symlink_metadata(staged)?.file_type().is_symlink() {
        bail!("refusing to install symlinked update binary");
    }
    let sibling_tmp = parent.join(format!(".lucidd-update-{}", uuid::Uuid::new_v4().simple()));
    fs::copy(staged, &sibling_tmp).with_context(|| {
        format!(
            "stage updated binary next to {} (check write permissions)",
            dest.display()
        )
    })?;
    if let Ok(file) = fs::OpenOptions::new().write(true).open(&sibling_tmp) {
        let _ = file.sync_all();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sibling_tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&sibling_tmp, dest)
            .with_context(|| format!("atomically replace {}", dest.display()))?;
    }
    #[cfg(windows)]
    {
        let backup = dest.with_extension("exe.old");
        let _ = fs::remove_file(&backup);
        if dest.exists() {
            fs::rename(dest, &backup)
                .with_context(|| format!("move running binary to {}", backup.display()))?;
        }
        if let Err(err) = fs::rename(&sibling_tmp, dest) {
            if let Err(rb_err) = fs::rename(&backup, dest) {
                bail!(
                    "install failed ({err}) and rollback from {} also failed ({rb_err})",
                    backup.display()
                );
            }
            let _ = fs::remove_file(&sibling_tmp);
            return Err(err).with_context(|| format!("install updated {}", dest.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_triple_maps_supported_platforms_and_rejects_unknown() {
        assert_eq!(
            target_triple_for("macos", "aarch64").unwrap(),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            target_triple_for("linux", "x86_64").unwrap(),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            target_triple_for("linux", "aarch64").unwrap(),
            "aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            target_triple_for("windows", "x86_64").unwrap(),
            "x86_64-pc-windows-msvc"
        );
        assert!(target_triple_for("freebsd", "x86_64").is_err());
    }

    #[test]
    fn version_comparison_handles_stable_and_prerelease_tags() {
        assert!(is_newer_release("0.2.0", "v0.2.1"));
        assert!(is_newer_release("0.2.0-rc12", "v0.2.0-rc13"));
        assert!(is_newer_release("0.2.0-rc12", "v0.2.0"));
        assert!(!is_newer_release("0.2.0", "v0.2.0"));
        assert!(!is_newer_release("0.2.0", "v0.2.0-rc12"));
        assert!(!is_newer_release("0.2.1", "v0.2.0"));
        assert!(!is_newer_release("0.2.0-rc13", "v0.2.0-rc12"));
    }

    #[test]
    fn sha256sums_selection_enforces_exact_match_and_safe_filename() {
        let good_hash = "a".repeat(64);
        let other_hash = "b".repeat(64);
        let sums = format!(
            "{good_hash}  lucidd-0.2.0-aarch64-apple-darwin.tar.gz\n\
             {other_hash}  lucidd-0.2.0-x86_64-pc-windows-msvc.zip\n"
        );
        let (file, hash) =
            select_verified_asset(&sums, "lucidd-", "-aarch64-apple-darwin.tar.gz").unwrap();
        assert_eq!(file, "lucidd-0.2.0-aarch64-apple-darwin.tar.gz");
        assert_eq!(hash, good_hash);

        // Missing match fails closed.
        assert!(
            select_verified_asset(&sums, "lucidd-", "-x86_64-unknown-linux-gnu.tar.gz").is_err()
        );

        // Path traversal in SHA256SUMS.txt fails closed.
        let evil = format!("{good_hash}  ../lucidd-0.2.0-aarch64-apple-darwin.tar.gz\n");
        assert!(
            select_verified_asset(&evil, "../lucidd-", "-aarch64-apple-darwin.tar.gz").is_err()
        );
    }

    #[test]
    fn archive_entry_validation_rejects_traversal_and_absolute_paths() {
        assert!(validate_archive_entry("lucidd").is_ok());
        assert!(validate_archive_entry("bin/lucidd.exe").is_ok());
        assert!(validate_archive_entry("../evil").is_err());
        assert!(validate_archive_entry("a/../../evil").is_err());
        assert!(validate_archive_entry("/etc/passwd").is_err());
        assert!(validate_archive_entry(r"C:\Windows\evil.exe").is_err());
        assert!(validate_archive_entry("bad\0name").is_err());
    }

    #[test]
    fn repo_and_tag_validators_enforce_safe_characters() {
        assert!(validate_repo("msitarzewski/phase").is_ok());
        assert!(validate_repo("bad/repo/extra").is_err());
        assert!(validate_repo("../evil").is_err());
        assert!(validate_tag("v0.2.0-rc12").is_ok());
        assert!(validate_tag("../v0.2.0").is_err());
        assert!(validate_tag("v0.2.0?foo=bar").is_err());
    }

    #[test]
    fn select_release_skips_drafts_and_prereleases_on_stable_channel() {
        let make = |tag: &str, draft: bool, prerelease: bool| GitHubRelease {
            tag_name: tag.to_string(),
            draft,
            prerelease,
            html_url: format!("https://github.com/msitarzewski/phase/releases/tag/{tag}"),
            assets: Vec::new(),
        };
        let list = vec![
            make("v0.3.0-draft", true, false),
            make("v0.3.0-rc1", false, true),
            make("v0.2.0", false, false),
            make("v0.2.0-rc46", false, true),
        ];
        let stable = select_release(list, false, DEFAULT_RELEASE_REPO).unwrap();
        assert_eq!(stable.tag_name, "v0.2.0");
        assert!(!stable.prerelease);

        let list_preview = vec![
            make("v0.3.0-draft", true, false),
            make("v0.3.0-rc1", false, true),
            make("v0.2.0", false, false),
        ];
        let preview = select_release(list_preview, true, DEFAULT_RELEASE_REPO).unwrap();
        assert_eq!(preview.tag_name, "v0.3.0-rc1");
        assert!(preview.prerelease);

        // Only prereleases available -> stable channel fails closed.
        let only_pre = vec![make("v0.2.0-rc46", false, true)];
        assert!(select_release(only_pre, false, DEFAULT_RELEASE_REPO).is_err());

        // Hyphenated prerelease tag mislabeled as prerelease=false -> stable channel fails closed.
        let mislabeled_pre = vec![make("v0.2.0-rc47", false, false)];
        assert!(select_release(mislabeled_pre, false, DEFAULT_RELEASE_REPO).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codesign_requirement_parses_cleanly_in_codesign() {
        let req = macos_codesign_requirement();
        assert!(
            req.starts_with('='),
            "codesign -R literal requirement must begin with '='"
        );
        let output = Command::new("/usr/bin/csreq")
            .args(["-r", &req, "-t"])
            .output()
            .expect("run /usr/bin/csreq");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "csreq rejected requirement syntax: {stderr}"
        );
        assert!(
            stdout.contains(LUCID_APPLE_TEAM_ID),
            "parsed requirement missing Team ID: {stdout}"
        );
    }
}
