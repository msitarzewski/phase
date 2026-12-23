// SPDX-License-Identifier: AGPL-3.0-or-later

//! Cross-platform Phase Boot USB key creator for LUCID Desktop.
//!
//! Security invariants:
//! - Zero `unsafe` code and zero external crate additions.
//! - Strictly filters drive discovery to external, physical, writable, non-system
//!   USB drives (never lists internal, virtual, disk-image, APFS synthetic,
//!   read-only, partition, or >2 TiB drives unless explicitly opted in).
//! - Validates every source `.img` file has a real Protective MBR (`0xEE`), a
//!   CRC32-verified GPT header (`EFI PART`), and an EFI System Partition GUID
//!   before allowing any flash.
//! - Requires explicit typed confirmation of the target drive's short ID
//!   (e.g., `disk4`, `sdb`, `Disk 2`) validated in Rust.
//! - Uses one-shot native OS elevation (macOS Admin dialog via `osascript`,
//!   Linux `pkexec`, Windows UAC `RunAs`) — never installs a standing root daemon.
//! - Re-validates device identity and exact byte size inside the elevated helper
//!   immediately before opening the raw block device (eliminating TOCTOU drive
//!   swap races), then performs a byte-exact SHA-256 readback check.

#![deny(unsafe_code)]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::{
    decode_release_sums_signature, ensure_private_dir, read_bounded_reqwest_bytes,
    require_main_window, AppController,
};

const SECTOR_SIZE: u64 = 512;
const MIN_BOOT_IMAGE_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_BOOT_IMAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const IMAGE_NAME: &str = "phase-boot-x86_64-usb.img";
const IMAGE_MIRRORS: [&str; 2] = [
    "https://boot.phasebased.net/stable/x86_64/phase-boot-x86_64-usb.img",
    "https://eu.boot.phasebased.net/stable/x86_64/phase-boot-x86_64-usb.img",
];
// A separate build-time trust anchor. Never learn a key from the mirror or the WebView.
const PHASE_BOOT_RELEASE_PUBKEY_HEX: Option<&str> =
    option_env!("PHASE_BOOT_RELEASE_ED25519_PUBKEY");
const DEFAULT_MAX_USB_BYTES: u64 = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB

/// EFI System Partition Type GUID (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`) in GPT mixed-endian layout.
const ESP_TYPE_GUID_BYTES: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

static USB_WRITE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct WriteLockGuard;

impl WriteLockGuard {
    fn acquire() -> Result<Self> {
        USB_WRITE_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| anyhow!("A USB image download or write is already in progress."))?;
        Ok(Self)
    }
}

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        USB_WRITE_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

struct TempPathGuard(PathBuf);

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbDriveInfo {
    /// OS device identifier (e.g. `/dev/disk4`, `/dev/sdb`, `\\.\PhysicalDrive2`).
    pub device: String,
    /// Short human identifier the user must type to confirm (e.g. `disk4`, `sdb`, `Disk 2`).
    pub short_id: String,
    /// Vendor/product label (e.g. `SanDisk Ultra USB 3.0`).
    pub name: String,
    pub size_bytes: u64,
    pub protocol: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootImageInspection {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub valid_gpt_uefi: bool,
    pub partition_label: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootUsbProgressEvent {
    pub stage: String,
    pub message: String,
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootUsbWriteResult {
    pub device: String,
    pub short_id: String,
    pub image_sha256: String,
    pub readback_sha256: String,
    pub bytes_written: u64,
    pub ejected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalBootImageCandidate {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
}

fn emit_progress(app: &AppHandle, stage: &str, message: impl Into<String>, percent: Option<u8>) {
    let _ = app.emit_to(
        "main",
        "usb-boot-progress",
        BootUsbProgressEvent {
            stage: stage.to_owned(),
            message: message.into(),
            percent,
        },
    );
}

fn release_key(pin: Option<&str>) -> Result<[u8; 32]> {
    let pin = pin.context(
        "Verified downloads are unavailable in this build. Use a release with a pinned Phase Boot key or choose a trusted local image.",
    )?;
    let mut key = [0; 32];
    hex::decode_to_slice(pin.trim(), &mut key).context("Invalid Phase Boot release public key.")?;
    if key[0] <= 1 && key[1..].iter().all(|&byte| byte == 0) {
        bail!("Invalid Phase Boot release public key.");
    }
    Ok(key)
}

fn parse_image_checksum(bytes: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(bytes).context("Invalid SHA-256 checksum file.")?;
    let mut fields = text.split_ascii_whitespace();
    let digest = fields.next().context("Empty SHA-256 checksum file.")?;
    if digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        || fields
            .next()
            .is_some_and(|name| name.strip_prefix('*').unwrap_or(name) != IMAGE_NAME)
        || fields.next().is_some()
    {
        bail!("Expected one SHA-256 checksum for the Phase Boot image.");
    }
    Ok(digest.to_ascii_lowercase())
}

fn verify_image_signature(key: &[u8; 32], sha256_hex: &str, signature: &[u8]) -> Result<()> {
    let signature = decode_release_sums_signature(signature)
        .map_err(|_| anyhow!("Invalid Phase Boot Ed25519 signature format."))?;
    let message = format!("phase-boot-usb-v1\n{sha256_hex}");
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(message.as_bytes(), &signature)
        .map_err(|_| anyhow!("Phase Boot Ed25519 signature verification failed."))
}

fn mirror_url(image: &str, suffix: &str) -> Result<url::Url> {
    if !image.starts_with("https://")
        || !IMAGE_MIRRORS.contains(&image)
        || !matches!(suffix, "" | ".sha256" | ".sig")
    {
        bail!("Only pinned Phase Boot HTTPS mirrors are allowed.");
    }
    Ok(url::Url::parse(&format!("{image}{suffix}"))?)
}

fn mirror_delegation_url(image: &str) -> Result<url::Url> {
    let base = mirror_url(image, "")?;
    base.join("delegation.json")
        .context("Invalid Phase Boot delegation URL.")
}

fn sha256_keyid(public_key: &[u8; 32]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key);
    format!("sha256:{}", hex::encode(digest.as_ref()))
}

fn parse_rfc3339_utc_epoch(text: &str) -> Result<u64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        bail!("Invalid delegation RFC 3339 UTC timestamp.");
    }
    let y: i64 = text[0..4].parse()?;
    let m: u32 = text[5..7].parse()?;
    let d: u32 = text[8..10].parse()?;
    let hh: u64 = text[11..13].parse()?;
    let mm: u64 = text[14..16].parse()?;
    let ss: u64 = text[17..19].parse()?;
    if !(1970..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
        || hh > 23
        || mm > 59
        || ss > 59
    {
        bail!("Out-of-range delegation timestamp.");
    }
    let y_adj = y - i64::from(m <= 2);
    let era = y_adj.div_euclid(400);
    let yoe = (y_adj - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    let days_u64 = u64::try_from(days).context("Pre-epoch delegation timestamp.")?;
    Ok(days_u64 * 86_400 + hh * 3600 + mm * 60 + ss)
}

fn verify_usb_delegation(root_key: &[u8; 32], bytes: &[u8], now_epoch: u64) -> Result<[u8; 32]> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SigEntry {
        keyid: String,
        sig: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DelegationDoc {
        #[serde(rename = "type")]
        kind: String,
        root_keyid: String,
        delegate_key: String,
        delegate_keyid: String,
        channels: Vec<String>,
        arches: Vec<String>,
        usages: Vec<String>,
        created_at: String,
        not_before: u64,
        expires_at: String,
        signatures: Vec<SigEntry>,
    }

    let doc: DelegationDoc =
        serde_json::from_slice(bytes).context("Invalid Phase Boot delegation JSON.")?;
    if doc.kind != "phase-delegation-v1" {
        bail!("Unsupported Phase Boot delegation type.");
    }
    let root_fp = sha256_keyid(root_key);
    if doc.root_keyid != root_fp {
        bail!("Delegation root key mismatch.");
    }
    if !doc.usages.iter().any(|u| u == "usb-image") {
        bail!("Delegation does not authorize USB image signing.");
    }
    if !doc.channels.iter().any(|c| c == "stable") || !doc.arches.iter().any(|a| a == "x86_64") {
        bail!("Delegation scope does not cover stable/x86_64.");
    }
    let _ = parse_rfc3339_utc_epoch(&doc.created_at)?;
    let expires = parse_rfc3339_utc_epoch(&doc.expires_at)?;
    if now_epoch < doc.not_before {
        bail!("Phase Boot delegation is not yet valid.");
    }
    if now_epoch >= expires {
        bail!("Phase Boot delegation has expired.");
    }
    let mut raw_val: serde_json::Value = serde_json::from_slice(bytes)?;
    raw_val
        .as_object_mut()
        .context("Delegation must be a JSON object.")?
        .remove("signatures");
    raw_val.sort_all_objects();
    let mut msg = b"phase-delegation-v1\n".to_vec();
    serde_json::to_writer(&mut msg, &raw_val)?;
    let verifier = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, root_key);
    let sig_ok = doc.signatures.iter().any(|entry| {
        entry.keyid == root_fp
            && decode_release_sums_signature(entry.sig.as_bytes())
                .is_ok_and(|sig| verifier.verify(&msg, &sig).is_ok())
    });
    if !sig_ok {
        bail!("Phase Boot delegation signature verification failed.");
    }
    let mut delegate = [0u8; 32];
    hex::decode_to_slice(&doc.delegate_key, &mut delegate)
        .context("Invalid delegated Ed25519 public key.")?;
    if doc.delegate_keyid != sha256_keyid(&delegate) {
        bail!("Delegated key fingerprint mismatch.");
    }
    Ok(delegate)
}

fn check_download_size(size: u64) -> Result<()> {
    if size > MAX_DOWNLOAD_BYTES {
        bail!("Phase Boot download exceeds the 512 MiB limit.");
    }
    Ok(())
}

async fn stream_image(
    mut response: reqwest::Response,
    path: PathBuf,
    mut progress: impl FnMut(u64, Option<u8>),
) -> Result<(TempPathGuard, String)> {
    let length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .map(|value| value.to_str()?.parse::<u64>().map_err(anyhow::Error::from))
        .transpose()
        .context("Invalid boot image length.")?
        .or_else(|| response.content_length());
    if let Some(size) = length {
        check_download_size(size)?;
        if size < MIN_BOOT_IMAGE_BYTES {
            bail!("Phase Boot image is too small.");
        }
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options
        .open(&path)
        .await
        .context("Cannot create a private boot image file.")?;
    let guard = TempPathGuard(path);
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut total = 0;
    let mut last_report = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Image download interrupted.")?
    {
        total += chunk.len() as u64;
        check_download_size(total)?;
        writer
            .write_all(&chunk)
            .await
            .context("Cannot save the boot image. Check available disk space.")?;
        hasher.update(&chunk);
        if total - last_report >= 1024 * 1024 {
            progress(total, length.map(|n| (total * 90 / n).min(90) as u8));
            last_report = total;
        }
    }
    if length.is_some_and(|size| size != total) {
        bail!("Downloaded image size does not match the advertised length.");
    }
    writer.flush().await?;
    writer.get_ref().sync_all().await?;
    Ok((guard, hex::encode(hasher.finish().as_ref())))
}

fn inspect_and_publish(
    temp: TempPathGuard,
    destination: &Path,
    digest: &str,
) -> Result<BootImageInspection> {
    let mut image = inspect_boot_image_file(&temp.0)?;
    if !image.valid_gpt_uefi {
        bail!("Downloaded image failed GPT UEFI inspection.");
    }
    if image.sha256 != digest {
        bail!("Boot image changed during verification.");
    }
    image.path = validate_image_path_chars(destination)?;
    image.file_name = IMAGE_NAME.to_owned();
    fs::rename(&temp.0, destination).context("Cannot save the verified boot image.")?;
    Ok(image)
}

async fn download_from_mirror<
    F: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
>(
    image: &str,
    dir: &Path,
    key: &[u8; 32],
    get: &impl Fn(url::Url) -> F,
    report: &impl Fn(&str, &str, Option<u8>),
) -> Result<BootImageInspection> {
    let fetch = async |suffix: &str| -> Result<reqwest::Response> {
        let response = get(mirror_url(image, suffix)?)
            .await
            .context("Cannot reach the Phase Boot mirror. Check your connection.")?;
        if response.status() != reqwest::StatusCode::OK {
            bail!(
                "The image or its verification files may not be published yet (HTTP {}).",
                response.status().as_u16()
            );
        }
        Ok(response)
    };
    let checksum = fetch(".sha256").await?;
    let expected = parse_image_checksum(&read_bounded_reqwest_bytes(checksum, 1024).await?)?;
    let sig = fetch(".sig").await?;
    let signature = read_bounded_reqwest_bytes(sig, 1024).await?;
    // If the mirror publishes a root-signed delegation.json alongside the USB
    // image, verify the full root -> delegation (usb-image/stable/x86_64/window)
    // chain before trusting the delegated release key.
    let signing_key = match get(mirror_delegation_url(image)?).await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => {
            let del_bytes = read_bounded_reqwest_bytes(resp, 64 * 1024).await?;
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .context("System clock before Unix epoch.")?
                .as_secs();
            verify_usb_delegation(key, &del_bytes, now_epoch)?
        }
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => *key,
        Ok(resp) => bail!(
            "Failed to fetch Phase Boot delegation (HTTP {}).",
            resp.status().as_u16()
        ),
        Err(_) => *key,
    };
    let response = fetch("").await?;
    let path = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
    let (temp, digest) = stream_image(response, path, |bytes, percent| {
        report(
            "download",
            &format!("Downloading x86_64 image… {} MiB", bytes / (1024 * 1024)),
            percent,
        );
    })
    .await?;

    report("sha256", "Checking SHA-256 checksum…", Some(92));
    if digest != expected {
        bail!("Phase Boot image SHA-256 checksum mismatch.");
    }
    report("ed25519", "Verifying Ed25519 release signature…", Some(95));
    verify_image_signature(&signing_key, &digest, &signature)?;
    report(
        "inspect",
        "Checking GPT, EFI partition and saved image…",
        Some(97),
    );
    let destination = dir.join(IMAGE_NAME);
    tokio::task::spawn_blocking(move || inspect_and_publish(temp, &destination, &digest))
        .await
        .context("Boot image inspection interrupted.")?
}

async fn try_image_mirrors<F: std::future::Future<Output = reqwest::Result<reqwest::Response>>>(
    dir: &Path,
    key: &[u8; 32],
    get: impl Fn(url::Url) -> F,
    report: impl Fn(&str, &str, Option<u8>),
) -> Result<BootImageInspection> {
    let mut failures = Vec::new();
    for mirror in IMAGE_MIRRORS {
        let message = if failures.is_empty() {
            "Contacting Phase Boot…"
        } else {
            "Trying the second Phase Boot mirror…"
        };
        report("download", message, Some(0));
        match download_from_mirror(mirror, dir, key, &get, &report).await {
            Ok(result) => return Ok(result),
            Err(err) => failures.push(err.to_string()),
        }
    }
    failures.dedup();
    bail!("No verified image available. {}", failures.join(" "))
}

async fn download_latest(app: &AppHandle, state_dir: &Path) -> Result<BootImageInspection> {
    let key = release_key(PHASE_BOOT_RELEASE_PUBKEY_HEX)?;
    let dir = state_dir.join("boot-images");
    if dir.is_symlink() {
        bail!("The private boot image directory must not be a symbolic link.");
    }
    ensure_private_dir(&dir)?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(15 * 60))
        .build()?;
    try_image_mirrors(
        &dir,
        &key,
        |url| client.get(url).send(),
        |stage, message, percent| emit_progress(app, stage, message, percent),
    )
    .await
}

#[tauri::command]
pub async fn download_verified_boot_image(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
) -> Result<BootImageInspection, String> {
    require_main_window(&window)?;
    let _guard = WriteLockGuard::acquire().map_err(|e| e.to_string())?;
    let image = download_latest(&app, &ctrl.state_dir)
        .await
        .map_err(|err| {
            let message = err.to_string();
            emit_progress(&app, "error", &message, None);
            message
        })?;
    emit_progress(&app, "verified", "Phase Boot image verified.", Some(100));
    Ok(image)
}

/// Pure-Rust IEEE 802.3 CRC32 (matches GPT header and partition array checksums).
fn ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn decode_gpt_utf16le_label(raw: &[u8]) -> Option<String> {
    let mut units = Vec::with_capacity(raw.len() / 2);
    for &[lo, hi] in raw.as_chunks::<2>().0 {
        let code = u16::from_le_bytes([lo, hi]);
        if code == 0 {
            break;
        }
        units.push(code);
    }
    if units.is_empty() {
        return None;
    }
    let decoded = String::from_utf16_lossy(&units).trim().to_owned();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn validate_image_path_chars(path: &Path) -> Result<String> {
    let s = path
        .to_str()
        .ok_or_else(|| anyhow!("Image path must be valid UTF-8."))?;
    if s.is_empty()
        || s.bytes()
            .any(|b| b == 0 || b == b'\n' || b == b'\r' || b < 0x20)
    {
        bail!("Image path contains unsupported control characters.");
    }
    Ok(s.to_owned())
}

/// Inspects a `.img` file: validates regular file bounds, Protective MBR,
/// CRC32-verified GPT header, EFI System Partition entry, and streaming SHA-256.
pub fn inspect_boot_image_file(path: &Path) -> Result<BootImageInspection> {
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("Boot image not found: {}", path.display()))?;
    let path_str = validate_image_path_chars(&canonical)?;
    let meta = fs::metadata(&canonical)
        .with_context(|| format!("Unable to read metadata for {}", canonical.display()))?;
    if !meta.is_file() {
        bail!("Selected path is not a regular file.");
    }
    let size_bytes = meta.len();
    let file_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "boot.img".to_owned());

    if size_bytes < MIN_BOOT_IMAGE_BYTES {
        return Ok(BootImageInspection {
            path: path_str,
            file_name,
            size_bytes,
            sha256: String::new(),
            valid_gpt_uefi: false,
            partition_label: None,
            error: Some(format!(
                "Image is too small ({size_bytes} bytes). Select a full Phase Boot GPT .img file."
            )),
        });
    }
    if size_bytes > MAX_BOOT_IMAGE_BYTES {
        return Ok(BootImageInspection {
            path: path_str,
            file_name,
            size_bytes,
            sha256: String::new(),
            valid_gpt_uefi: false,
            partition_label: None,
            error: Some(
                "Image exceeds the 4 GiB safety limit for Phase Boot USB images.".to_owned(),
            ),
        });
    }
    if size_bytes % SECTOR_SIZE != 0 {
        return Ok(BootImageInspection {
            path: path_str,
            file_name,
            size_bytes,
            sha256: String::new(),
            valid_gpt_uefi: false,
            partition_label: None,
            error: Some("Image size is not 512-byte sector aligned.".to_owned()),
        });
    }

    let mut file = File::open(&canonical)
        .with_context(|| format!("Unable to open {}", canonical.display()))?;
    let mut header_sectors = [0u8; 3 * 512];
    file.read_exact(&mut header_sectors)
        .context("Failed to read MBR and GPT headers from boot image")?;

    let mbr = &header_sectors[0..512];
    let gpt = &header_sectors[512..1024];
    let entry0 = &header_sectors[1024..1152];

    let mut validation_error: Option<String> = None;
    let mut partition_label: Option<String> = None;

    if mbr[510] != 0x55 || mbr[511] != 0xAA || mbr[450] != 0xEE {
        validation_error =
            Some("Missing Protective MBR (0xEE) signature — not a GPT UEFI disk image.".to_owned());
    } else if &gpt[0..8] != b"EFI PART" {
        validation_error =
            Some("Missing GPT 'EFI PART' header at LBA 1 — not a valid UEFI image.".to_owned());
    } else {
        let hdr_size = u32::from_le_bytes([gpt[12], gpt[13], gpt[14], gpt[15]]) as usize;
        let expected_crc = u32::from_le_bytes([gpt[16], gpt[17], gpt[18], gpt[19]]);
        if !(92..=512).contains(&hdr_size) {
            validation_error = Some(format!("Invalid GPT header size ({hdr_size} bytes)."));
        } else {
            let mut zeroed = gpt[..hdr_size].to_vec();
            zeroed[16..20].fill(0);
            let actual_crc = ieee_crc32(&zeroed);
            if actual_crc != expected_crc {
                validation_error =
                    Some("GPT header CRC32 checksum failed — image may be corrupted.".to_owned());
            } else if entry0[0..16] != ESP_TYPE_GUID_BYTES {
                validation_error = Some(
                    "First GPT partition is not an EFI System Partition (ef00) — refused for safety."
                        .to_owned(),
                );
            } else {
                partition_label = decode_gpt_utf16le_label(&entry0[56..128]);
            }
        }
    }

    // Streaming hardware-accelerated SHA-256 across the entire image.
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = hex::encode(hasher.finish().as_ref());

    Ok(BootImageInspection {
        path: path_str,
        file_name,
        size_bytes,
        sha256,
        valid_gpt_uefi: validation_error.is_none(),
        partition_label,
        error: validation_error,
    })
}

/// Checks whether a macOS device identifier is a safe external whole disk (`/dev/diskN`, N >= 1).
#[cfg(any(target_os = "macos", test))]
pub fn is_valid_macos_whole_disk(dev: &str) -> Option<String> {
    let short = dev.strip_prefix("/dev/")?;
    let digits = short.strip_prefix("disk")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    if num == 0 {
        return None;
    }
    Some(short.to_owned())
}

/// Checks whether a Linux device identifier is a safe whole block disk (`/dev/sdX`, `/dev/nvme...`, etc.).
#[cfg(any(target_os = "linux", test))]
pub fn is_valid_linux_whole_disk(dev: &str) -> Option<String> {
    let short = dev.strip_prefix("/dev/")?;
    if short.is_empty()
        || short.len() > 32
        || !short
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    for forbidden_prefix in ["loop", "ram", "zram", "dm-", "sr", "fd", "md"] {
        if short.starts_with(forbidden_prefix) {
            return None;
        }
    }
    Some(short.to_owned())
}

/// Checks whether a Windows physical disk path is `\\.\PhysicalDriveN` with N >= 1.
#[cfg(any(target_os = "windows", test))]
pub fn is_valid_windows_physical_drive(dev: &str) -> Option<u32> {
    let digits = dev.strip_prefix(r"\\.\PhysicalDrive")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    if num == 0 {
        return None;
    }
    Some(num)
}

#[cfg(any(target_os = "macos", test))]
fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Parses `<key>WholeDisks</key><array><string>disk4</string>...</array>` from
/// `diskutil list -plist external physical` without external crates or Python.
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_diskutil_whole_disks(plist_xml: &str) -> Vec<String> {
    let Some(key_pos) = plist_xml.find("<key>WholeDisks</key>") else {
        return Vec::new();
    };
    let rest = &plist_xml[key_pos + "<key>WholeDisks</key>".len()..];
    let Some(arr_start) = rest.find("<array>") else {
        return Vec::new();
    };
    let after_start = &rest[arr_start + "<array>".len()..];
    let Some(arr_end) = after_start.find("</array>") else {
        return Vec::new();
    };
    let body = &after_start[..arr_end];
    let mut disks = Vec::new();
    let mut cursor = body;
    while let Some(s_start) = cursor.find("<string>") {
        let after_tag = &cursor[s_start + "<string>".len()..];
        let Some(s_end) = after_tag.find("</string>") else {
            break;
        };
        let disk_id = unescape_xml_entities(after_tag[..s_end].trim());
        let dev = format!("/dev/{disk_id}");
        if is_valid_macos_whole_disk(&dev).is_some() && !disks.contains(&disk_id) {
            disks.push(disk_id);
        }
        cursor = &after_tag[s_end + "</string>".len()..];
    }
    disks
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlistValue {
    Bool(bool),
    Int(u64),
    Str(String),
}

#[cfg(any(target_os = "macos", test))]
fn extract_plist_value(plist_xml: &str, key: &str) -> Option<PlistValue> {
    let needle = format!("<key>{key}</key>");
    let key_pos = plist_xml.find(&needle)?;
    let rest = plist_xml[key_pos + needle.len()..].trim_start();
    if rest.starts_with("<true/>") {
        Some(PlistValue::Bool(true))
    } else if rest.starts_with("<false/>") {
        Some(PlistValue::Bool(false))
    } else if let Some(after) = rest.strip_prefix("<integer>") {
        let end = after.find("</integer>")?;
        let val = after[..end].trim().parse::<u64>().ok()?;
        Some(PlistValue::Int(val))
    } else if let Some(after) = rest.strip_prefix("<string>") {
        let end = after.find("</string>")?;
        Some(PlistValue::Str(unescape_xml_entities(after[..end].trim())))
    } else {
        None
    }
}

/// Validates and extracts a safe external USB drive from `diskutil info -plist /dev/diskN`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_diskutil_info(
    disk_id: &str,
    plist_xml: &str,
    allow_large: bool,
) -> Option<UsbDriveInfo> {
    let device = format!("/dev/{disk_id}");
    let short_id = is_valid_macos_whole_disk(&device)?;

    // Fail-closed: Internal must explicitly be false.
    match extract_plist_value(plist_xml, "Internal") {
        Some(PlistValue::Bool(false)) => {}
        _ => return None,
    }
    match extract_plist_value(plist_xml, "WholeDisk") {
        Some(PlistValue::Bool(true)) => {}
        _ => return None,
    }
    match extract_plist_value(plist_xml, "WritableMedia") {
        Some(PlistValue::Bool(true)) => {}
        _ => return None,
    }
    if let Some(PlistValue::Str(vop)) = extract_plist_value(plist_xml, "VirtualOrPhysical") {
        if !vop.eq_ignore_ascii_case("Physical") {
            return None;
        }
    }
    let protocol = match extract_plist_value(plist_xml, "BusProtocol") {
        Some(PlistValue::Str(s)) if !s.is_empty() => s,
        _ => "Unknown".to_owned(),
    };
    let proto_lc = protocol.to_ascii_lowercase();
    if matches!(proto_lc.as_str(), "disk image" | "virtual" | "apfs") {
        return None;
    }
    let size_bytes = match extract_plist_value(plist_xml, "TotalSize") {
        Some(PlistValue::Int(sz)) if sz > 0 => sz,
        _ => return None,
    };
    if !allow_large && size_bytes > DEFAULT_MAX_USB_BYTES {
        return None;
    }

    let name = match extract_plist_value(plist_xml, "MediaName") {
        Some(PlistValue::Str(s)) if !s.is_empty() => s,
        _ => match extract_plist_value(plist_xml, "IORegistryEntryName") {
            Some(PlistValue::Str(s)) if !s.is_empty() => s,
            _ => "External USB Drive".to_owned(),
        },
    };

    Some(UsbDriveInfo {
        device,
        short_id,
        name,
        size_bytes,
        protocol,
    })
}

/// Validates and extracts safe external USB drives from Linux `lsblk -J -b`.
#[cfg(any(target_os = "linux", test))]
pub fn parse_linux_lsblk_json(
    raw_json: &str,
    root_pkname: &str,
    allow_large: bool,
) -> Vec<UsbDriveInfo> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return Vec::new();
    };
    let Some(devices) = parsed.get("blockdevices").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        if dev.get("type").and_then(|v| v.as_str()) != Some("disk") {
            continue;
        }
        let Some(name) = dev.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if !root_pkname.is_empty() && name == root_pkname {
            continue;
        }
        let device = format!("/dev/{name}");
        let Some(short_id) = is_valid_linux_whole_disk(&device) else {
            continue;
        };
        let is_ro = match dev.get("ro") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1),
            Some(serde_json::Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
            _ => true,
        };
        if is_ro {
            continue;
        }
        let is_rm = match dev.get("rm") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1),
            Some(serde_json::Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
            _ => false,
        };
        let tran = dev
            .get("tran")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !is_rm && tran != "usb" {
            continue;
        }
        let size_bytes = match dev.get("size") {
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
            _ => 0,
        };
        if size_bytes == 0 || (!allow_large && size_bytes > DEFAULT_MAX_USB_BYTES) {
            continue;
        }
        let model = dev
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("External USB Drive")
            .to_owned();
        let protocol = if tran.is_empty() {
            "Removable".to_owned()
        } else {
            tran.to_ascii_uppercase()
        };
        out.push(UsbDriveInfo {
            device,
            short_id,
            name: model,
            size_bytes,
            protocol,
        });
    }
    out
}

/// Validates and extracts safe external USB drives from Windows PowerShell `Get-Disk | ConvertTo-Json`.
#[cfg(any(target_os = "windows", test))]
pub fn parse_windows_disks_json(raw_json: &str, allow_large: bool) -> Vec<UsbDriveInfo> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    let items: Vec<&serde_json::Value> = match &parsed {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        serde_json::Value::Object(_) => vec![&parsed],
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let Some(num) = item.get("Number").and_then(|v| v.as_u64()) else {
            continue;
        };
        if num == 0 {
            continue;
        }
        let bus = item
            .get("BusType")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !bus.eq_ignore_ascii_case("USB") {
            continue;
        }
        if item.get("IsSystem").and_then(|v| v.as_bool()) != Some(false) {
            continue;
        }
        if item.get("IsBoot").and_then(|v| v.as_bool()) != Some(false) {
            continue;
        }
        if item.get("IsReadOnly").and_then(|v| v.as_bool()) != Some(false) {
            continue;
        }
        if item.get("IsOffline").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let size_bytes = item.get("Size").and_then(|v| v.as_u64()).unwrap_or(0);
        if size_bytes == 0 || (!allow_large && size_bytes > DEFAULT_MAX_USB_BYTES) {
            continue;
        }
        let name = item
            .get("FriendlyName")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("USB Drive")
            .to_owned();
        out.push(UsbDriveInfo {
            device: format!(r"\\.\PhysicalDrive{num}"),
            short_id: format!("Disk {num}"),
            name,
            size_bytes,
            protocol: "USB".to_owned(),
        });
    }
    out
}

/// Shell single-quote escaping (`'foo' -> ''\''foo'\'''`), rejecting NUL/control bytes.
#[cfg(any(unix, test))]
fn shell_single_quote(value: &str) -> Result<String> {
    if value
        .bytes()
        .any(|b| b == 0 || b == b'\n' || b == b'\r' || b < 0x20)
    {
        bail!("Unsafe control character in path argument.");
    }
    Ok(format!("'{}'", value.replace('\'', r"'\''")))
}

async fn list_eligible_drives_platform(allow_large: bool) -> Result<Vec<UsbDriveInfo>> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/sbin/diskutil")
            .args(["list", "-plist", "external", "physical"])
            .output()
            .await
            .context("Failed to run diskutil list")?;
        if !out.status.success() {
            bail!(
                "diskutil list failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let xml = String::from_utf8_lossy(&out.stdout);
        let disk_ids = parse_macos_diskutil_whole_disks(&xml);
        let mut drives = Vec::new();
        for disk_id in disk_ids {
            let info_out = Command::new("/usr/sbin/diskutil")
                .args(["info", "-plist", &format!("/dev/{disk_id}")])
                .output()
                .await;
            if let Ok(res) = info_out {
                if res.status.success() {
                    let info_xml = String::from_utf8_lossy(&res.stdout);
                    if let Some(drive) = parse_macos_diskutil_info(&disk_id, &info_xml, allow_large)
                    {
                        drives.push(drive);
                    }
                }
            }
        }
        Ok(drives)
    }

    #[cfg(target_os = "linux")]
    {
        let root_src = Command::new("findmnt")
            .args(["-no", "SOURCE", "/"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        let root_pk = if root_src.starts_with("/dev/") {
            Command::new("lsblk")
                .args(["-no", "PKNAME", &root_src])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let out = Command::new("lsblk")
            .args(["-J", "-b", "-o", "NAME,SIZE,TYPE,RM,TRAN,MODEL,RO"])
            .output()
            .await
            .context("Failed to run lsblk")?;
        if !out.status.success() {
            bail!(
                "lsblk failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(parse_linux_lsblk_json(&raw, &root_pk, allow_large))
    }

    #[cfg(target_os = "windows")]
    {
        let ps_cmd = "Get-Disk | Select-Object Number,FriendlyName,BusType,Size,IsSystem,IsBoot,IsReadOnly,IsOffline | ConvertTo-Json -Compress";
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_cmd])
            .output()
            .await
            .context("Failed to enumerate USB drives via PowerShell Get-Disk")?;
        if !out.status.success() {
            bail!(
                "PowerShell Get-Disk failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(parse_windows_disks_json(&raw, allow_large))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = allow_large;
        bail!("Direct USB creation is supported on macOS, Linux, and Windows.");
    }
}

fn write_private_script(state_dir: &Path, filename: &str, contents: &str) -> Result<TempPathGuard> {
    let dir = state_dir.join("usb-boot-tmp");
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(filename);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .with_context(|| format!("Failed to create helper script at {}", path.display()))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(TempPathGuard(path))
}

#[cfg(target_os = "macos")]
fn stage_image_for_elevated_write(
    state_dir: &Path,
    image: &BootImageInspection,
) -> Result<(TempPathGuard, BootImageInspection)> {
    let dir = state_dir.join("usb-boot-tmp");
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let staged_path = dir.join(format!("staged-{}.img", uuid::Uuid::new_v4()));
    let guard = TempPathGuard(staged_path.clone());
    let copied = fs::copy(&image.path, &staged_path).with_context(|| {
        format!(
            "Failed to stage boot image {} for elevated write",
            image.file_name
        )
    })?;
    if copied != image.size_bytes {
        bail!(
            "Staged boot image size mismatch (expected {} bytes, copied {} bytes).",
            image.size_bytes,
            copied
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o600))?;
    }
    let staged_str = validate_image_path_chars(&staged_path)?;
    let mut staged_image = image.clone();
    staged_image.path = staged_str;
    Ok((guard, staged_image))
}

#[cfg(any(target_os = "macos", test))]
fn build_macos_elevated_writer_script(
    image: &BootImageInspection,
    drive: &UsbDriveInfo,
    eject_after: bool,
) -> Result<String> {
    let short_id = is_valid_macos_whole_disk(&drive.device)
        .ok_or_else(|| anyhow!("Refused invalid macOS disk target: {}", drive.device))?;
    let quoted_img = shell_single_quote(&image.path)?;
    let read_blocks = image.size_bytes.div_ceil(1_048_576);
    let eject_flag = if eject_after { "1" } else { "0" };

    Ok(format!(
        r#"#!/bin/sh
set -eu
DEV='/dev/{short_id}'
RAW_DEV='/dev/r{short_id}'
IMG={quoted_img}
IMG_SIZE='{img_size}'
EXPECTED_SHA='{expected_sha}'
EXPECTED_DISK_SIZE='{expected_disk_size}'
READ_BLOCKS='{read_blocks}'
EJECT='{eject_flag}'

# TOCTOU re-validation inside the elevated context immediately before writing.
PLIST_TMP=$(mktemp /tmp/phase-usb-info.XXXXXX)
ERR_TMP=$(mktemp /tmp/phase-usb-err.XXXXXX)
trap 'rm -f "$PLIST_TMP" "$ERR_TMP"' EXIT

if ! /usr/sbin/diskutil info -plist "$DEV" > "$PLIST_TMP" 2>"$ERR_TMP"; then
  echo "diskutil info failed: $(cat "$ERR_TMP")" >&2
  exit 1
fi
INTERNAL=$(/usr/bin/plutil -extract Internal raw -o - "$PLIST_TMP" 2>/dev/null || echo "true")
WHOLE=$(/usr/bin/plutil -extract WholeDisk raw -o - "$PLIST_TMP" 2>/dev/null || echo "false")
WRITABLE=$(/usr/bin/plutil -extract WritableMedia raw -o - "$PLIST_TMP" 2>/dev/null || echo "false")
TOTAL_SIZE=$(/usr/bin/plutil -extract TotalSize raw -o - "$PLIST_TMP" 2>/dev/null || echo "0")

if [ "$INTERNAL" != "false" ] || [ "$WHOLE" != "true" ] || [ "$WRITABLE" != "true" ]; then
  echo "REFUSED: $DEV is no longer an eligible external writable whole disk." >&2
  exit 2
fi
if [ "$TOTAL_SIZE" != "$EXPECTED_DISK_SIZE" ]; then
  echo "REFUSED: $DEV size changed before write (expected $EXPECTED_DISK_SIZE, saw $TOTAL_SIZE)." >&2
  exit 3
fi

if ! /usr/sbin/diskutil unmountDisk force "$DEV" >/dev/null 2>"$ERR_TMP"; then
  echo "Failed to unmount $DEV: $(cat "$ERR_TMP")" >&2
  exit 1
fi
/bin/sleep 1

if ! /bin/dd if="$IMG" of="$RAW_DEV" bs=1m conv=sync >/dev/null 2>"$ERR_TMP"; then
  echo "Failed to write $RAW_DEV: $(cat "$ERR_TMP")" >&2
  exit 1
fi
/bin/sync

READBACK_SHA=$(/bin/dd if="$RAW_DEV" bs=1048576 count="$READ_BLOCKS" 2>"$ERR_TMP" | /usr/bin/head -c "$IMG_SIZE" | /usr/bin/shasum -a 256 | /usr/bin/awk '{{print $1}}')
if [ "$READBACK_SHA" != "$EXPECTED_SHA" ]; then
  echo "SHA256_MISMATCH expected=$EXPECTED_SHA actual=$READBACK_SHA ($(head -n 2 "$ERR_TMP" | tr '\n' ' '))" >&2
  exit 4
fi

EJECTED=0
if [ "$EJECT" = "1" ]; then
  if /usr/sbin/diskutil eject "$DEV" >/dev/null 2>&1; then
    EJECTED=1
  fi
fi
printf 'PHASE_USB_OK sha256=%s ejected=%s\n' "$READBACK_SHA" "$EJECTED"
"#,
        img_size = image.size_bytes,
        expected_sha = image.sha256,
        expected_disk_size = drive.size_bytes,
    ))
}

#[cfg(any(target_os = "linux", test))]
fn build_linux_elevated_writer_script(
    image: &BootImageInspection,
    drive: &UsbDriveInfo,
    eject_after: bool,
) -> Result<String> {
    let short_id = is_valid_linux_whole_disk(&drive.device)
        .ok_or_else(|| anyhow!("Refused invalid Linux disk target: {}", drive.device))?;
    let quoted_img = shell_single_quote(&image.path)?;
    let eject_flag = if eject_after { "1" } else { "0" };

    Ok(format!(
        r#"#!/bin/sh
set -eu
DEV='/dev/{short_id}'
SHORT='{short_id}'
IMG={quoted_img}
IMG_SIZE='{img_size}'
EXPECTED_SHA='{expected_sha}'
EXPECTED_DISK_SIZE='{expected_disk_size}'
EJECT='{eject_flag}'

ROOT_SRC=$(findmnt -no SOURCE / 2>/dev/null || true)
ROOT_PK=""
case "$ROOT_SRC" in
  /dev/*) ROOT_PK=$(lsblk -no PKNAME "$ROOT_SRC" 2>/dev/null | head -n1 || true) ;;
esac
if [ -n "$ROOT_PK" ] && [ "$SHORT" = "$ROOT_PK" ]; then
  echo "REFUSED: $DEV is the system root disk." >&2
  exit 2
fi
DEV_META=$(lsblk -dn -b -o TYPE,RO,SIZE "$DEV" 2>/dev/null | awk '{{print $1 ":" $2 ":" $3}}')
if [ "$DEV_META" != "disk:0:$EXPECTED_DISK_SIZE" ]; then
  echo "REFUSED: $DEV metadata changed before write ($DEV_META)." >&2
  exit 3
fi

for part in $(lsblk -ln -o NAME "$DEV" | tail -n +2); do
  umount "/dev/$part" >/dev/null 2>&1 || true
done

dd if="$IMG" of="$DEV" bs=4M conv=fsync status=none
sync

READBACK_SHA=$(head -c "$IMG_SIZE" "$DEV" | sha256sum | awk '{{print $1}}')
if [ "$READBACK_SHA" != "$EXPECTED_SHA" ]; then
  echo "SHA256_MISMATCH expected=$EXPECTED_SHA actual=$READBACK_SHA" >&2
  exit 4
fi

EJECTED=0
if [ "$EJECT" = "1" ]; then
  if command -v eject >/dev/null 2>&1 && eject "$DEV" >/dev/null 2>&1; then
    EJECTED=1
  fi
fi
printf 'PHASE_USB_OK sha256=%s ejected=%s\n' "$READBACK_SHA" "$EJECTED"
"#,
        img_size = image.size_bytes,
        expected_sha = image.sha256,
        expected_disk_size = drive.size_bytes,
    ))
}

fn parse_writer_ok_line(stdout: &str) -> Option<(String, bool)> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("PHASE_USB_OK ") {
            let mut sha = None;
            let mut ejected = false;
            for part in rest.split_whitespace() {
                if let Some(v) = part.strip_prefix("sha256=") {
                    if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                        sha = Some(v.to_ascii_lowercase());
                    }
                } else if let Some(v) = part.strip_prefix("ejected=") {
                    ejected = v == "1" || v.eq_ignore_ascii_case("true");
                }
            }
            if let Some(sha_hex) = sha {
                return Some((sha_hex, ejected));
            }
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_elevated_write_error(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.contains("User canceled") || trimmed.contains("-128") {
        return "Administrator authorization was cancelled. No changes were made.".to_owned();
    }
    if trimmed.contains("Operation not permitted")
        && (trimmed.contains("/dev/rdisk") || trimmed.contains("/dev/disk"))
    {
        return "macOS blocked raw USB write (Operation not permitted). Grant LUCID Full Disk Access in System Settings -> Privacy & Security -> Full Disk Access, relaunch LUCID, and retry — or burn from Terminal with `make -C boot burn-usb`.".to_owned();
    }
    format!(
        "USB write failed: {}",
        if trimmed.is_empty() {
            "elevated helper exited with an error"
        } else {
            trimmed
        }
    )
}

// Probe only the selected disk's mounted volumes from the foreground app.
// Raw device access normally requires root, even when TCC allows this app.
#[cfg(any(target_os = "macos", test))]
fn check_volume_access(
    plist: &str,
    mut probe: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let tag = "<key>MountPoint</key>";
    for (pos, _) in plist.match_indices(tag) {
        let Some(PlistValue::Str(mount)) = extract_plist_value(&plist[pos..], "MountPoint") else {
            bail!("Could not determine the USB mount point. Reconnect the drive and retry.");
        };
        if mount.is_empty() {
            continue;
        }
        // macOS `diskutil list -plist` always reports POSIX mount points.
        // Validate POSIX syntax directly so the cross-platform unit test does
        // not fail on Windows where `Path::new("/Volumes/...").is_absolute()`
        // is false.
        if !mount.starts_with('/') || mount.trim_start_matches('/').is_empty() {
            bail!("Refused unexpected USB mount point.");
        }
        let path = Path::new(&mount);
        if let Err(err) = probe(path) {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                bail!("macOS blocked access to this USB drive. Allow LUCID under System Settings → Privacy & Security → Files and Folders → Removable Volumes, then reopen LUCID and retry. No data was written.");
            }
            return Err(err)
                .context("Cannot read the mounted USB volume. Reconnect the drive and retry.");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn preflight_macos_volumes(drive: &UsbDriveInfo) -> Result<()> {
    let output = Command::new("/usr/sbin/diskutil")
        .args(["list", "-plist", &drive.device])
        .output()
        .await
        .context("Cannot list the selected USB drive's volumes.")?;
    if !output.status.success() {
        bail!("Cannot inspect USB volumes. Reconnect the drive and retry.");
    }
    let plist = String::from_utf8(output.stdout)?;
    tokio::task::spawn_blocking(move || {
        check_volume_access(&plist, |path| {
            fs::read_dir(path)?.next().transpose()?;
            Ok(())
        })
    })
    .await?
}

async fn run_elevated_write_platform(
    app: &AppHandle,
    state_dir: &Path,
    image: &BootImageInspection,
    drive: &UsbDriveInfo,
    eject_after: bool,
) -> Result<(String, bool)> {
    #[cfg(target_os = "macos")]
    {
        emit_progress(
            app,
            "preflight",
            "Checking removable volume access…",
            Some(15),
        );
        preflight_macos_volumes(drive).await?;
        // Stage the image inside LUCID's own private state directory so the
        // elevated osascript child never trips macOS TCC on ~/Downloads or ~/Desktop.
        let state_dir_owned = state_dir.to_path_buf();
        let image_owned = image.clone();
        let (_staged_guard, staged_image) = tokio::task::spawn_blocking(move || {
            stage_image_for_elevated_write(&state_dir_owned, &image_owned)
        })
        .await
        .context("Failed to stage boot image")??;
        let script = build_macos_elevated_writer_script(&staged_image, drive, eject_after)?;
        let guard = write_private_script(
            state_dir,
            &format!("write-{}.sh", uuid::Uuid::new_v4()),
            &script,
        )?;
        let script_str = validate_image_path_chars(&guard.0)?;
        emit_progress(
            app,
            "elevating",
            "Waiting for macOS administrator permission…",
            Some(25),
        );
        emit_progress(
            app,
            "writing",
            format!(
                "Writing {} to {} and verifying SHA-256 readback…",
                image.file_name, drive.short_id
            ),
            Some(55),
        );
        let out = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                r#"do shell script "/bin/sh " & quoted form of (item 1 of argv) with administrator privileges with prompt "LUCID needs administrator permission to erase and write the Phase Boot USB drive.""#,
                "-e",
                "end run",
                "--",
                &script_str,
            ])
            .output()
            .await
            .context("Failed to launch macOS administrator prompt")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            bail!("{}", format_macos_elevated_write_error(&stderr));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_writer_ok_line(&stdout)
            .ok_or_else(|| anyhow!("USB write completed without a verified SHA-256 confirmation."))
    }

    #[cfg(target_os = "linux")]
    {
        let script = build_linux_elevated_writer_script(image, drive, eject_after)?;
        let guard = write_private_script(
            state_dir,
            &format!("write-{}.sh", uuid::Uuid::new_v4()),
            &script,
        )?;
        let script_str = validate_image_path_chars(&guard.0)?;
        emit_progress(
            app,
            "elevating",
            "Waiting for administrator permission (Polkit)…",
            Some(25),
        );
        emit_progress(
            app,
            "writing",
            format!(
                "Writing {} to {} and verifying SHA-256 readback…",
                image.file_name, drive.short_id
            ),
            Some(55),
        );
        let out = Command::new("pkexec")
            .args(["/bin/sh", &script_str])
            .output()
            .await
            .context("Failed to launch pkexec administrator prompt")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if out.status.code() == Some(126) || stderr.contains("dismissed") {
                bail!("Administrator authorization was cancelled. No changes were made.");
            }
            bail!(
                "USB write failed: {}",
                if stderr.is_empty() {
                    "elevated helper exited with an error".to_owned()
                } else {
                    stderr
                }
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_writer_ok_line(&stdout)
            .ok_or_else(|| anyhow!("USB write completed without a verified SHA-256 confirmation."))
    }

    #[cfg(target_os = "windows")]
    {
        let disk_num = is_valid_windows_physical_drive(&drive.device)
            .ok_or_else(|| anyhow!("Refused invalid Windows disk target: {}", drive.device))?;
        let status_file = state_dir
            .join("usb-boot-tmp")
            .join(format!("status-{}.txt", uuid::Uuid::new_v4()));
        let status_guard = TempPathGuard(status_file.clone());
        let ps_escape = |s: &str| s.replace('\'', "''");
        let ps_script = format!(
            r#"$ErrorActionPreference = 'Stop'
$diskNum = {disk_num}
$imgPath = '{img}'
$imgSize = [int64]{img_size}
$expectedSha = '{sha}'
$expectedDiskSize = [int64]{disk_size}
$statusPath = '{status}'

$d = Get-Disk -Number $diskNum
if ($d.BusType -ne 'USB' -or $d.IsSystem -or $d.IsBoot -or $d.IsReadOnly -or [int64]$d.Size -ne $expectedDiskSize) {{
  throw "REFUSED: Disk $diskNum failed final USB safety check."
}}
Get-Partition -DiskNumber $diskNum -ErrorAction SilentlyContinue | Where-Object {{ $_.DriveLetter }} | ForEach-Object {{
  Remove-PartitionAccessPath -DiskNumber $diskNum -PartitionNumber $_.PartitionNumber -AccessPath "$($_.DriveLetter):\" -ErrorAction SilentlyContinue
}}
Clear-Disk -Number $diskNum -RemoveData -RemoveOEM -Confirm:$false -ErrorAction SilentlyContinue

$rawPath = "\\.\PhysicalDrive$diskNum"
$buf = New-Object byte[] (1024 * 1024)
$inFs = [System.IO.File]::OpenRead($imgPath)
$outFs = New-Object System.IO.FileStream($rawPath, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite)
try {{
  while (($read = $inFs.Read($buf, 0, $buf.Length)) -gt 0) {{
    $outFs.Write($buf, 0, $read)
  }}
  $outFs.Flush()
  $outFs.Position = 0
  $sha256 = [System.Security.Cryptography.SHA256]::Create()
  $remaining = $imgSize
  while ($remaining -gt 0) {{
    $toRead = [int][Math]::Min($buf.Length, $remaining)
    $r = $outFs.Read($buf, 0, $toRead)
    if ($r -le 0) {{ throw "Short readback from USB drive." }}
    $null = $sha256.TransformBlock($buf, 0, $r, $buf, 0)
    $remaining -= $r
  }}
  $null = $sha256.TransformFinalBlock($buf, 0, 0)
  $actual = ([System.BitConverter]::ToString($sha256.Hash) -replace '-', '').ToLowerInvariant()
  if ($actual -ne $expectedSha) {{
    throw "SHA256_MISMATCH expected=$expectedSha actual=$actual"
  }}
  Set-Content -Path $statusPath -Value "PHASE_USB_OK sha256=$actual ejected=0" -Encoding Ascii
}} finally {{
  $inFs.Dispose()
  $outFs.Dispose()
}}
"#,
            img = ps_escape(&image.path),
            img_size = image.size_bytes,
            sha = ps_escape(&image.sha256),
            disk_size = drive.size_bytes,
            status = ps_escape(&status_guard.0.to_string_lossy()),
        );
        let script_guard = write_private_script(
            state_dir,
            &format!("write-{}.ps1", uuid::Uuid::new_v4()),
            &ps_script,
        )?;
        let _ = eject_after;
        emit_progress(
            app,
            "elevating",
            "Waiting for Windows administrator (UAC) approval…",
            Some(25),
        );
        emit_progress(
            app,
            "writing",
            format!(
                "Writing {} to {} and verifying SHA-256 readback…",
                image.file_name, drive.short_id
            ),
            Some(55),
        );
        let launcher = format!(
            "$p = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File','{}'); exit $p.ExitCode",
            ps_escape(&script_guard.0.to_string_lossy())
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
            .output()
            .await
            .context("Failed to launch Windows UAC elevation prompt")?;
        if !out.status.success() {
            bail!("Windows USB write was cancelled or failed.");
        }
        let status_text = fs::read_to_string(&status_guard.0)
            .context("USB write did not produce a verified SHA-256 confirmation.")?;
        parse_writer_ok_line(&status_text)
            .ok_or_else(|| anyhow!("USB write completed without a verified SHA-256 confirmation."))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (app, state_dir, image, drive, eject_after);
        bail!("Direct USB creation is supported on macOS, Linux, and Windows.");
    }
}

/// Scans `~/Downloads` (shallow, non-recursive) for recently downloaded `phase-boot-*.img` files.
#[tauri::command]
pub async fn discover_local_boot_images(
    window: tauri::WebviewWindow,
) -> Result<Vec<LocalBootImageCandidate>, String> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let mut results = Vec::new();
        let Some(dl_dir) = dirs::download_dir() else {
            return Ok::<Vec<LocalBootImageCandidate>, anyhow::Error>(results);
        };
        let Ok(entries) = fs::read_dir(&dl_dir) else {
            return Ok(results);
        };
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lc = name.to_ascii_lowercase();
            if !(lc.starts_with("phase-boot") && lc.ends_with(".img")) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file()
                || meta.len() < MIN_BOOT_IMAGE_BYTES
                || meta.len() > MAX_BOOT_IMAGE_BYTES
            {
                continue;
            }
            let modified = meta.modified().ok();
            candidates.push((modified, path, name, meta.len()));
        }
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, path, file_name, size_bytes) in candidates.into_iter().take(6) {
            if let Ok(path_str) = validate_image_path_chars(&path) {
                results.push(LocalBootImageCandidate {
                    path: path_str,
                    file_name,
                    size_bytes,
                });
            }
        }
        Ok(results)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_boot_usb_drives(
    window: tauri::WebviewWindow,
    allow_large: Option<bool>,
) -> Result<Vec<UsbDriveInfo>, String> {
    require_main_window(&window)?;
    list_eligible_drives_platform(allow_large.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_boot_usb_image(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> Result<Option<BootImageInspection>, String> {
    require_main_window(&window)?;
    let dialog_app = app.clone();
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let Some(file) = dialog_app
            .dialog()
            .file()
            .set_title("Choose Phase Boot USB Image (.img)")
            .add_filter("Phase Boot Disk Image", &["img"])
            .blocking_pick_file()
        else {
            return Ok::<Option<BootImageInspection>, anyhow::Error>(None);
        };
        let path = file
            .into_path()
            .map_err(|_| anyhow!("Selected image must be a local filesystem file."))?;
        Ok(Some(inspect_boot_image_file(&path)?))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn inspect_boot_usb_image(
    window: tauri::WebviewWindow,
    path: String,
) -> Result<BootImageInspection, String> {
    require_main_window(&window)?;
    let trimmed = path.trim().to_owned();
    if trimmed.is_empty() {
        return Err("Image path is required.".to_owned());
    }
    tokio::task::spawn_blocking(move || inspect_boot_image_file(Path::new(&trimmed)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn write_boot_usb_image(
    window: tauri::WebviewWindow,
    app: AppHandle,
    ctrl: State<'_, Arc<AppController>>,
    image_path: String,
    expected_sha256: String,
    device: String,
    confirm_short_id: String,
    allow_large: Option<bool>,
    eject_after: Option<bool>,
) -> Result<BootUsbWriteResult, String> {
    require_main_window(&window)?;
    let _guard = WriteLockGuard::acquire().map_err(|e| e.to_string())?;
    let allow_large = allow_large.unwrap_or(false);
    let eject_after = eject_after.unwrap_or(true);

    emit_progress(
        &app,
        "validating",
        "Validating GPT UEFI boot image and target USB drive…",
        Some(10),
    );

    let img_path = PathBuf::from(image_path.trim());
    let image = tokio::task::spawn_blocking(move || inspect_boot_image_file(&img_path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if !image.valid_gpt_uefi {
        let msg = image
            .error
            .unwrap_or_else(|| "Selected image failed GPT UEFI validation.".to_owned());
        emit_progress(&app, "error", &msg, None);
        return Err(msg);
    }

    if image.sha256 != expected_sha256 {
        let msg = "The selected image has changed. Choose or download it again before writing.";
        emit_progress(&app, "error", msg, None);
        return Err(msg.to_owned());
    }

    let drives = list_eligible_drives_platform(allow_large)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            emit_progress(&app, "error", &msg, None);
            msg
        })?;
    let Some(drive) = drives.into_iter().find(|d| d.device == device.trim()) else {
        let msg = format!(
            "Target drive {} is not an eligible external physical USB drive.",
            device.trim()
        );
        emit_progress(&app, "error", &msg, None);
        return Err(msg);
    };

    if !confirm_short_id
        .trim()
        .eq_ignore_ascii_case(&drive.short_id)
    {
        let msg = format!(
            "Confirmation mismatch. Type '{}' exactly to erase and write this drive.",
            drive.short_id
        );
        emit_progress(&app, "error", &msg, None);
        return Err(msg);
    }

    if drive.size_bytes < image.size_bytes {
        let msg = format!(
            "USB drive ({} bytes) is smaller than the image ({} bytes).",
            drive.size_bytes, image.size_bytes
        );
        emit_progress(&app, "error", &msg, None);
        return Err(msg);
    }

    let (readback_sha256, ejected) =
        match run_elevated_write_platform(&app, &ctrl.state_dir, &image, &drive, eject_after).await
        {
            Ok(res) => res,
            Err(err) => {
                let msg = err.to_string();
                emit_progress(&app, "error", &msg, None);
                return Err(msg);
            }
        };

    if readback_sha256 != image.sha256 {
        let msg = "SHA-256 readback mismatch — the USB drive did not match the image bytes.";
        emit_progress(&app, "error", msg, None);
        return Err(msg.to_owned());
    }

    emit_progress(
        &app,
        "done",
        if ejected {
            format!(
                "Verified SHA-256 readback and safely ejected {}.",
                drive.short_id
            )
        } else {
            format!("Verified SHA-256 readback on {}.", drive.short_id)
        },
        Some(100),
    );

    Ok(BootUsbWriteResult {
        device: drive.device,
        short_id: drive.short_id,
        image_sha256: image.sha256,
        readback_sha256,
        bytes_written: image.size_bytes,
        ejected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn new_signer() -> Ed25519KeyPair {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    #[test]
    fn image_signature_binds_domain_digest_and_release_key() {
        let signer = new_signer();
        let public = release_key(Some(&hex::encode(signer.public_key()))).unwrap();
        let wrong_key = new_signer().public_key().as_ref().try_into().unwrap();
        let hash = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"release").as_ref());
        let sig = signer.sign(format!("phase-boot-usb-v1\n{hash}").as_bytes());
        verify_image_signature(&public, &hash, sig.as_ref()).unwrap();
        verify_image_signature(&public, &hash, hex::encode(sig.as_ref()).as_bytes()).unwrap();
        assert!(verify_image_signature(&public, &"0".repeat(64), sig.as_ref()).is_err());
        assert!(verify_image_signature(&wrong_key, &hash, sig.as_ref()).is_err());
        let unprefixed = signer.sign(hash.as_bytes());
        assert!(verify_image_signature(&public, &hash, unprefixed.as_ref()).is_err());
        assert!(release_key(None).is_err());
        assert!(release_key(Some(&"0".repeat(64))).is_err());
        assert!(release_key(Some("abcd")).is_err());
    }

    #[test]
    fn image_checksum_rejects_ambiguous_or_unrelated_entries() {
        let hash = "ab".repeat(32);
        let sums = format!("{}  {IMAGE_NAME}\n", hash.to_ascii_uppercase());
        assert_eq!(parse_image_checksum(sums.as_bytes()).unwrap(), hash);
        assert_eq!(parse_image_checksum(hash.as_bytes()).unwrap(), hash);
        for invalid in [
            sums.repeat(2),
            format!("{hash} other.img"),
            "z".repeat(64),
            "ab".to_owned(),
        ] {
            assert!(parse_image_checksum(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn only_pinned_https_image_and_sidecars_are_allowed() {
        for mirror in IMAGE_MIRRORS {
            for suffix in ["", ".sha256", ".sig"] {
                assert_eq!(
                    mirror_url(mirror, suffix).unwrap().as_str(),
                    format!("{mirror}{suffix}")
                );
            }
            assert!(mirror_url(&mirror.replace("https:", "http:"), "").is_err());
            assert!(mirror_url(&mirror.replace("https://", "https://user@"), "").is_err());
            assert!(mirror_url(mirror, "?extra").is_err());
        }
        assert!(mirror_url("https://example.org/image.img", "").is_err());
    }

    #[tokio::test]
    async fn download_caps_advertised_and_streamed_bytes() {
        check_download_size(512 * 1024 * 1024).unwrap();
        assert!(check_download_size(512 * 1024 * 1024 + 1).is_err());
        let response = tauri::http::Response::builder()
            .header("Content-Length", (MAX_DOWNLOAD_BYTES + 1).to_string())
            .body(reqwest::Body::from(Vec::new()))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversize.part");
        assert!(stream_image(response.into(), path.clone(), |_, _| {})
            .await
            .is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn bad_primary_digest_retries_all_sidecars_and_only_publishes_signed_image() {
        use base64::Engine as _;
        use sha2::Digest as _;
        use std::cell::RefCell;

        let dir = tempfile::tempdir().unwrap();
        let signer = new_signer();
        let key = signer.public_key().as_ref().try_into().unwrap();
        let image = build_synthetic_gpt_uefi_image(1024 * 1024, "PHASE_ESP");
        let digest = hex::encode(sha2::Sha256::digest(&image));
        let sig = signer.sign(format!("phase-boot-usb-v1\n{digest}").as_bytes());
        let encoded = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());
        let requests = RefCell::new(Vec::new());
        let stages = RefCell::new(Vec::new());
        let get = |url: url::Url| {
            let url = url.as_str();
            requests.borrow_mut().push(url.to_owned());
            if url.ends_with("/delegation.json") {
                return std::future::ready(Ok(tauri::http::Response::builder()
                    .status(404)
                    .body(Vec::<u8>::new())
                    .unwrap()
                    .into()));
            }
            let body = if url.ends_with(".sha256") {
                let sum = if url.starts_with(IMAGE_MIRRORS[0]) {
                    "a".repeat(64)
                } else {
                    digest.clone()
                };
                format!("{sum}  {IMAGE_NAME}\n").into_bytes()
            } else if url.ends_with(".sig") {
                format!("{encoded}\n").into_bytes()
            } else {
                image.clone()
            };
            std::future::ready(Ok(tauri::http::Response::new(body).into()))
        };
        let saved = try_image_mirrors(dir.path(), &key, &get, |stage, _, _| {
            stages.borrow_mut().push(stage.to_owned());
        })
        .await
        .unwrap();
        assert_eq!(saved.sha256, digest);
        assert_eq!(saved.file_name, IMAGE_NAME);
        let expected: Vec<_> = IMAGE_MIRRORS
            .iter()
            .flat_map(|base| {
                let del = mirror_delegation_url(base).unwrap().to_string();
                [
                    format!("{base}.sha256"),
                    format!("{base}.sig"),
                    del,
                    (*base).to_owned(),
                ]
            })
            .collect();
        assert_eq!(*requests.borrow(), expected);
        assert!(stages.borrow().ends_with(&[
            "sha256".to_owned(),
            "ed25519".to_owned(),
            "inspect".to_owned()
        ]));

        let wrong_key = new_signer().public_key().as_ref().try_into().unwrap();
        let failure = try_image_mirrors(dir.path(), &wrong_key, get, |_, _, _| {})
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("SHA-256 checksum mismatch"));
        assert!(failure
            .to_string()
            .contains("Ed25519 signature verification failed"));
        assert_eq!(fs::read(&saved.path).unwrap(), image);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn verified_file_is_private_and_published_only_after_reinspection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.part");
        let dest = dir.path().join(IMAGE_NAME);
        let bytes = build_synthetic_gpt_uefi_image(2 * 1024 * 1024, "PHASE_ESP");
        let response = tauri::http::Response::new(bytes.clone());
        let mut progress = 0;
        let (temp, digest) = stream_image(response.into(), path.clone(), |n, _| progress = n)
            .await
            .unwrap();
        assert_eq!(progress, bytes.len() as u64);
        assert!(!dest.exists());
        let image = inspect_and_publish(temp, &dest, &digest).unwrap();
        assert_eq!(image.sha256, digest);
        assert!(image.valid_gpt_uefi);
        assert!(!path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut changed = bytes.clone();
        changed[2048] ^= 1;
        fs::write(&path, &changed).unwrap();
        assert!(inspect_and_publish(TempPathGuard(path.clone()), &dest, &digest).is_err());
        assert!(!path.exists());
        changed[510] = 0;
        let invalid_hash =
            hex::encode(ring::digest::digest(&ring::digest::SHA256, &changed).as_ref());
        fs::write(&path, &changed).unwrap();
        assert!(inspect_and_publish(TempPathGuard(path.clone()), &dest, &invalid_hash).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(dest).unwrap(), bytes);
    }

    #[test]
    fn volume_preflight_checks_all_mounted_volumes_before_elevation() {
        let plist = "<key>MountPoint</key><string>/Volumes/A &amp; B</string>
                     <key>MountPoint</key><string>/Volumes/C</string>";
        let mut checked = Vec::new();
        let err = check_volume_access(plist, |path| {
            checked.push(path.to_owned());
            if checked.len() == 2 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            checked,
            [Path::new("/Volumes/A & B"), Path::new("/Volumes/C")]
        );
        assert!(err.to_string().contains("Removable Volumes"));
        check_volume_access("<dict/>", |_| panic!("unmounted")).unwrap();
        for bad in ["/", "///", "Volumes/Relative"] {
            let bad_plist = format!("<key>MountPoint</key><string>{bad}</string>");
            assert!(
                check_volume_access(&bad_plist, |_| panic!("should reject {bad}")).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    fn build_synthetic_gpt_uefi_image(size_bytes: usize, label: &str) -> Vec<u8> {
        let mut img = vec![0u8; size_bytes];
        // Protective MBR (LBA 0)
        img[450] = 0xEE;
        img[510] = 0x55;
        img[511] = 0xAA;

        // Primary GPT Header (LBA 1)
        let gpt = &mut img[512..1024];
        gpt[0..8].copy_from_slice(b"EFI PART");
        gpt[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        gpt[12..16].copy_from_slice(&92u32.to_le_bytes());
        let crc = ieee_crc32(&gpt[..92]);
        gpt[16..20].copy_from_slice(&crc.to_le_bytes());

        // Partition Entry 0 (LBA 2): EFI System Partition GUID + UTF-16LE label
        let entry0 = &mut img[1024..1152];
        entry0[0..16].copy_from_slice(&ESP_TYPE_GUID_BYTES);
        for (i, unit) in label.encode_utf16().take(36).enumerate() {
            let bytes = unit.to_le_bytes();
            entry0[56 + i * 2] = bytes[0];
            entry0[56 + i * 2 + 1] = bytes[1];
        }
        img
    }

    #[test]
    fn inspect_accepts_valid_gpt_uefi_image_and_computes_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phase-boot-x86_64-usb.img");
        let bytes = build_synthetic_gpt_uefi_image(2 * 1024 * 1024, "PHASE_ESP");
        fs::write(&path, &bytes).unwrap();

        let inspected = inspect_boot_image_file(&path).unwrap();
        assert!(inspected.valid_gpt_uefi, "{inspected:?}");
        assert_eq!(inspected.partition_label.as_deref(), Some("PHASE_ESP"));
        assert_eq!(inspected.size_bytes, 2 * 1024 * 1024);
        assert_eq!(inspected.sha256.len(), 64);
        assert!(inspected.error.is_none());
    }

    #[test]
    fn inspect_rejects_corrupt_gpt_crc_and_non_esp_images() {
        let dir = tempfile::tempdir().unwrap();

        // Corrupt CRC
        let mut corrupt = build_synthetic_gpt_uefi_image(2 * 1024 * 1024, "PHASE_ESP");
        corrupt[512 + 16] ^= 0xFF;
        let corrupt_path = dir.path().join("corrupt.img");
        fs::write(&corrupt_path, &corrupt).unwrap();
        let res = inspect_boot_image_file(&corrupt_path).unwrap();
        assert!(!res.valid_gpt_uefi);
        assert!(res.error.as_deref().unwrap_or("").contains("CRC32"));

        // Non-ESP partition type GUID
        let mut non_esp = build_synthetic_gpt_uefi_image(2 * 1024 * 1024, "DATA");
        non_esp[1024] ^= 0x01;
        let non_esp_path = dir.path().join("non-esp.img");
        fs::write(&non_esp_path, &non_esp).unwrap();
        let res2 = inspect_boot_image_file(&non_esp_path).unwrap();
        assert!(!res2.valid_gpt_uefi);
        assert!(res2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("EFI System Partition"));
    }

    #[test]
    fn macos_plist_parser_filters_internal_virtual_apfs_and_oversized_disks() {
        let list_xml = r#"
        <plist><dict>
            <key>WholeDisks</key>
            <array>
                <string>disk0</string>
                <string>disk4</string>
                <string>disk4s1</string>
                <string>disk5</string>
            </array>
        </dict></plist>"#;
        // disk0 and partition disk4s1 are rejected immediately.
        assert_eq!(
            parse_macos_diskutil_whole_disks(list_xml),
            vec!["disk4", "disk5"]
        );

        let valid_usb = r#"
        <plist><dict>
            <key>Internal</key><false/>
            <key>WholeDisk</key><true/>
            <key>WritableMedia</key><true/>
            <key>VirtualOrPhysical</key><string>Physical</string>
            <key>BusProtocol</key><string>USB</string>
            <key>TotalSize</key><integer>32000000000</integer>
            <key>MediaName</key><string>SanDisk &amp; Ultra</string>
        </dict></plist>"#;
        let parsed = parse_macos_diskutil_info("disk4", valid_usb, false).unwrap();
        assert_eq!(parsed.device, "/dev/disk4");
        assert_eq!(parsed.short_id, "disk4");
        assert_eq!(parsed.name, "SanDisk & Ultra");
        assert_eq!(parsed.protocol, "USB");

        let internal_ssd = valid_usb.replace("<false/>", "<true/>");
        assert!(parse_macos_diskutil_info("disk4", &internal_ssd, false).is_none());

        let disk_image = valid_usb.replace("<string>USB</string>", "<string>Disk Image</string>");
        assert!(parse_macos_diskutil_info("disk4", &disk_image, false).is_none());

        let huge_backup = valid_usb.replace("32000000000", "4000000000000");
        assert!(parse_macos_diskutil_info("disk4", &huge_backup, false).is_none());
        assert!(parse_macos_diskutil_info("disk4", &huge_backup, true).is_some());
    }

    #[test]
    fn linux_and_windows_parsers_block_system_and_non_usb_disks() {
        let lsblk = r#"{
            "blockdevices": [
                {"name": "nvme0n1", "size": 512000000000, "type": "disk", "rm": false, "tran": "nvme", "model": "Root SSD", "ro": false},
                {"name": "sda", "size": 64000000000, "type": "disk", "rm": true, "tran": "usb", "model": "Kingston DataTraveler", "ro": false},
                {"name": "sdb", "size": 64000000000, "type": "disk", "rm": true, "tran": "usb", "model": "ReadOnly", "ro": true},
                {"name": "loop0", "size": 134217728, "type": "disk", "rm": true, "tran": "usb", "model": "Loop", "ro": false}
            ]
        }"#;
        let linux_drives = parse_linux_lsblk_json(lsblk, "nvme0n1", false);
        assert_eq!(linux_drives.len(), 1);
        assert_eq!(linux_drives[0].device, "/dev/sda");
        assert_eq!(linux_drives[0].short_id, "sda");

        let win_json = r#"[
            {"Number": 0, "FriendlyName": "OS NVMe", "BusType": "NVMe", "Size": 1000000000000, "IsSystem": true, "IsBoot": true, "IsReadOnly": false, "IsOffline": false},
            {"Number": 2, "FriendlyName": "Samsung BAR Plus", "BusType": "USB", "Size": 64000000000, "IsSystem": false, "IsBoot": false, "IsReadOnly": false, "IsOffline": false},
            {"Number": 3, "FriendlyName": "External Backup", "BusType": "USB", "Size": 4000000000000, "IsSystem": false, "IsBoot": false, "IsReadOnly": false, "IsOffline": false}
        ]"#;
        let win_drives = parse_windows_disks_json(win_json, false);
        assert_eq!(win_drives.len(), 1);
        assert_eq!(win_drives[0].device, r"\\.\PhysicalDrive2");
        assert_eq!(win_drives[0].short_id, "Disk 2");
        assert_eq!(
            is_valid_windows_physical_drive(r"\\.\PhysicalDrive2"),
            Some(2)
        );
        assert_eq!(is_valid_windows_physical_drive(r"\\.\PhysicalDrive0"), None);
    }

    #[test]
    fn writer_scripts_embed_toctou_checks_and_parse_ok_line() {
        let img = BootImageInspection {
            path: "/Users/alice/Downloads/phase-boot-x86_64-usb.img".to_owned(),
            file_name: "phase-boot-x86_64-usb.img".to_owned(),
            size_bytes: 135_283_200,
            sha256: "a".repeat(64),
            valid_gpt_uefi: true,
            partition_label: Some("PHASE_ESP".to_owned()),
            error: None,
        };
        let mac_drive = UsbDriveInfo {
            device: "/dev/disk4".to_owned(),
            short_id: "disk4".to_owned(),
            name: "USB Stick".to_owned(),
            size_bytes: 32_000_000_000,
            protocol: "USB".to_owned(),
        };
        let mac_script = build_macos_elevated_writer_script(&img, &mac_drive, true).unwrap();
        assert!(mac_script.contains("EXPECTED_DISK_SIZE='32000000000'"));
        assert!(mac_script.contains("plutil -extract Internal"));
        assert!(mac_script.contains("RAW_DEV='/dev/rdisk4'"));
        assert!(mac_script.contains("unmountDisk force"));
        assert!(mac_script.contains("bs=1m conv=sync"));

        let lin_drive = UsbDriveInfo {
            device: "/dev/sdb".to_owned(),
            short_id: "sdb".to_owned(),
            name: "USB Stick".to_owned(),
            size_bytes: 32_000_000_000,
            protocol: "USB".to_owned(),
        };
        let lin_script = build_linux_elevated_writer_script(&img, &lin_drive, false).unwrap();
        assert!(lin_script.contains("DEV_META"));
        assert!(lin_script.contains("disk:0:$EXPECTED_DISK_SIZE"));

        let ok = parse_writer_ok_line(&format!(
            "noise\nPHASE_USB_OK sha256={} ejected=1\n",
            "b".repeat(64)
        ));
        assert_eq!(ok, Some(("b".repeat(64), true)));
        assert!(parse_writer_ok_line("PHASE_USB_OK sha256=short ejected=1").is_none());
    }

    #[test]
    fn macos_tcc_raw_disk_denial_gives_actionable_guidance() {
        let msg = format_macos_elevated_write_error(
            "7:199: execution error: Failed to write /dev/rdisk19: dd: /dev/rdisk19: Operation not permitted (1)",
        );
        assert!(msg.contains("Full Disk Access"));
        assert!(msg.contains("burn-usb"));

        let cancelled = format_macos_elevated_write_error("execution error: User canceled. (-128)");
        assert!(cancelled.contains("cancelled"));

        let other = format_macos_elevated_write_error("SHA256_MISMATCH");
        assert_eq!(other, "USB write failed: SHA256_MISMATCH");
    }

    #[test]
    fn usb_delegation_enforces_root_signature_usage_scope_and_expiry() {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair as _};

        let root = Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).unwrap();
        let release = Ed25519KeyPair::from_seed_unchecked(&[9u8; 32]).unwrap();
        let root_pub: [u8; 32] = root.public_key().as_ref().try_into().unwrap();
        let rel_pub: [u8; 32] = release.public_key().as_ref().try_into().unwrap();
        let now = parse_rfc3339_utc_epoch("2030-01-01T12:00:00Z").unwrap();
        let root_fp = sha256_keyid(&root_pub);

        let sign_doc = |mut doc: serde_json::Value| -> Vec<u8> {
            doc.sort_all_objects();
            let mut msg = b"phase-delegation-v1\n".to_vec();
            serde_json::to_writer(&mut msg, &doc).unwrap();
            let sig = base64::engine::general_purpose::STANDARD.encode(root.sign(&msg).as_ref());
            doc["signatures"] = serde_json::json!([{"keyid": root_fp, "sig": sig}]);
            serde_json::to_vec(&doc).unwrap()
        };

        let base = serde_json::json!({
            "type": "phase-delegation-v1",
            "root_keyid": sha256_keyid(&root_pub),
            "delegate_key": hex::encode(rel_pub),
            "delegate_keyid": sha256_keyid(&rel_pub),
            "channels": ["stable"],
            "arches": ["x86_64"],
            "usages": ["usb-image"],
            "created_at": "2030-01-01T00:00:00Z",
            "not_before": now - 60,
            "expires_at": "2030-01-02T00:00:00Z"
        });
        assert_eq!(
            verify_usb_delegation(&root_pub, &sign_doc(base.clone()), now).unwrap(),
            rel_pub
        );
        // Reject boot-manifest-only delegation, wrong channel, wrong arch, and expired window.
        for (field, val) in [
            ("usages", serde_json::json!(["boot-manifest"])),
            ("channels", serde_json::json!(["nightly"])),
            ("arches", serde_json::json!(["arm64"])),
            ("expires_at", serde_json::json!("2030-01-01T12:00:00Z")),
        ] {
            let mut bad = base.clone();
            bad[field] = val;
            assert!(
                verify_usb_delegation(&root_pub, &sign_doc(bad), now).is_err(),
                "expected rejection for {field}"
            );
        }
    }
}
