// SPDX-License-Identifier: AGPL-3.0-or-later
//! Curated one-click starter text + vision models (Wave 1 Day-0 UX).
//!
//! Mirrors the LUMEN curated image download pattern in `image_engine.rs`:
//! pinned Hugging Face URLs with exact size, SHA-256 and GGUF header checks,
//! an HTTPS-only origin and redirect allowlist, Tor fail-closed, explicit
//! permission, and atomic `.tmp` writes with RAII cleanup plus a startup
//! orphan sweep.
//!
//! A completed download is persisted as an `approved_model_sources` entry
//! (source [`STARTER_SOURCE`]) so startup hydration restores it and Auto mode
//! boots the llama.cpp worker. When a llama.cpp worker is already live, the
//! GGUF and its companion `mmproj` are hot-imported into the
//! [`ModelRegistry`] so the model appears in `/api/lucid/models` and Chat with
//! vision immediately, with no restart.
//!
//! Every file this module writes or deletes lives strictly inside
//! `<artifact_dir>/starter-models/<id>/`. Downloading never opts the node into
//! providing: DHT publication stays gated by the existing provide allowlist.
use crate::{
    content::ContentPlane,
    node_config::{ensure_private_dir, ApprovedModelSource, NodeConfigStore},
    registry::{InstalledModel, ModelCapabilities, ModelCid, ModelRegistry},
};
use anyhow::{bail, ensure, Context, Result};
use futures_util::StreamExt;
use phase_artifact_server::ArtifactStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// `ApprovedModelSource::source` tag for models installed by this module.
pub const STARTER_SOURCE: &str = "starter";
const STARTER_DIR_NAME: &str = "starter-models";
const MAX_REDIRECTS: usize = 5;
const STARTER_CONTEXT_LENGTH: u32 = 8192;
const CANCEL_POLL: Duration = Duration::from_millis(500);
const STALL_TIMEOUT: Duration = Duration::from_secs(90);
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;
const TOR_ERROR: &str = "Starter model downloads are disabled in Tor mode";
const PERMISSION_ERROR: &str = "Explicit user permission is required to download a starter model";
const CANCELLED: &str = "Download cancelled";

#[derive(Clone, Copy, Debug)]
struct StarterFileSpec {
    filename: &'static str,
    url: &'static str,
    size_bytes: u64,
    sha256: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct StarterModelSpec {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    recommended_ram_gib: u32,
    supports_vision: bool,
    model: StarterFileSpec,
    mmproj: Option<StarterFileSpec>,
}

impl StarterModelSpec {
    fn files(&self) -> impl Iterator<Item = &StarterFileSpec> {
        std::iter::once(&self.model).chain(self.mmproj.as_ref())
    }

    fn total_bytes(&self) -> u64 {
        self.files().map(|file| file.size_bytes).sum()
    }

    fn file_count(&self) -> usize {
        self.files().count()
    }

    /// The registry CID of a GGUF is its SHA-256, so the pin is the CID.
    fn model_cid(&self) -> Result<ModelCid> {
        ModelCid::from_hex(self.model.sha256)
    }
}

/// Pinned against the Hugging Face API (all repos `gated=False`).
const STARTER_MODELS: &[StarterModelSpec] = &[
    StarterModelSpec {
        id: "gemma-3-4b-it",
        name: "Gemma 3 4B",
        description: "Compact fast text + vision starter for 8-16 GB devices",
        recommended_ram_gib: 8,
        supports_vision: true,
        model: StarterFileSpec {
            filename: "gemma-3-4b-it-Q4_K_M.gguf",
            url: "https://huggingface.co/ggml-org/gemma-3-4b-it-GGUF/resolve/main/gemma-3-4b-it-Q4_K_M.gguf",
            size_bytes: 2_489_757_856,
            sha256: "882e8d2db44dc554fb0ea5077cb7e4bc49e7342a1f0da57901c0802ea21a0863",
        },
        mmproj: Some(StarterFileSpec {
            filename: "mmproj-model-f16.gguf",
            url: "https://huggingface.co/ggml-org/gemma-3-4b-it-GGUF/resolve/main/mmproj-model-f16.gguf",
            size_bytes: 851_251_104,
            sha256: "8c0fb064b019a6972856aaae2c7e4792858af3ca4561be2dbf649123ba6c40cb",
        }),
    },
    StarterModelSpec {
        id: "gemma-4-12b-it",
        name: "Gemma 4 12B",
        description: "Balanced everyday text + vision model for 16-24 GB devices",
        recommended_ram_gib: 16,
        supports_vision: true,
        model: StarterFileSpec {
            filename: "gemma-4-12b-it-Q4_K_M.gguf",
            url: "https://huggingface.co/unsloth/gemma-4-12b-it-GGUF/resolve/main/gemma-4-12b-it-Q4_K_M.gguf",
            size_bytes: 7_121_861_440,
            sha256: "0a270ec9fe6b34f4a0d33992b6135117b484ebc4766ab76b51d4ae8c457e4c42",
        },
        mmproj: Some(StarterFileSpec {
            filename: "mmproj-F16.gguf",
            url: "https://huggingface.co/unsloth/gemma-4-12b-it-GGUF/resolve/main/mmproj-F16.gguf",
            size_bytes: 175_115_840,
            sha256: "91f086971e56d7a7d8d39e271873fccdb49541bd259d6e02c401a4f1cb7a219e",
        }),
    },
    StarterModelSpec {
        id: "gemma-4-26b-a4b",
        name: "Gemma 4 26B-A4B MoE",
        description: "Fast sparse MoE text + vision model for 24-32 GB or clusters",
        recommended_ram_gib: 24,
        supports_vision: true,
        model: StarterFileSpec {
            filename: "gemma-4-26B-A4B-it-UD-Q4_K_M.gguf",
            url: "https://huggingface.co/unsloth/gemma-4-26B-A4B-it-GGUF/resolve/main/gemma-4-26B-A4B-it-UD-Q4_K_M.gguf",
            size_bytes: 16_947_541_728,
            sha256: "f2c28b3dc4776931ac6f879e11f203dec637ea0f14267a86ec8f6165f63f293f",
        },
        mmproj: Some(StarterFileSpec {
            filename: "mmproj-F16.gguf",
            url: "https://huggingface.co/unsloth/gemma-4-26B-A4B-it-GGUF/resolve/main/mmproj-F16.gguf",
            size_bytes: 1_193_058_784,
            sha256: "418a6d8723067cd712235facbbc5cba6c8fbbd413fc1292d2aace5a027d5a42f",
        }),
    },
    StarterModelSpec {
        id: "qwen3.6-35b-a3b",
        name: "Qwen 3.6 35B-A3B MoE",
        description: "High-capability reasoning & vision MoE for 32-48+ GB or clusters",
        recommended_ram_gib: 32,
        supports_vision: true,
        model: StarterFileSpec {
            filename: "Qwen3.6-35B-A3B-UD-Q4_K_M.gguf",
            url: "https://huggingface.co/unsloth/Qwen3.6-35B-A3B-GGUF/resolve/main/Qwen3.6-35B-A3B-UD-Q4_K_M.gguf",
            size_bytes: 22_134_528_992,
            sha256: "ac0e2c1189e055faa36eff361580e79c5bd6f8e76bffb4ce547f167d53e31a61",
        },
        mmproj: Some(StarterFileSpec {
            filename: "mmproj-F16.gguf",
            url: "https://huggingface.co/unsloth/Qwen3.6-35B-A3B-GGUF/resolve/main/mmproj-F16.gguf",
            size_bytes: 899_283_680,
            sha256: "8971ee4f331ff0a4c609374f32984b3d4e6dc086c0aa35f1d637fad1829e887f",
        }),
    },
];

/// Verify an approved starter-catalog source against its pinned SHA-256
/// digest (both the primary GGUF weights and companion mmproj projector)
/// before startup hydration imports or publishes it.
pub fn verify_approved_starter_source(source: &ApprovedModelSource) -> Result<()> {
    if source.source != STARTER_SOURCE {
        return Ok(());
    }
    let spec = starter_spec(&source.name).with_context(|| {
        format!(
            "unknown starter model '{}' in approved_model_sources",
            source.name
        )
    })?;
    verify_starter_file(&source.path, &spec.model)
        .with_context(|| format!("pinned digest check failed for starter model '{}'", spec.id))?;
    if let Some(mmproj_spec) = &spec.mmproj {
        let mmproj_path = source.mmproj_path.as_ref().with_context(|| {
            format!(
                "starter model '{}' is missing its pinned vision projector path",
                spec.id
            )
        })?;
        verify_starter_file(mmproj_path, mmproj_spec).with_context(|| {
            format!(
                "pinned digest check failed for starter projector '{}'",
                spec.id
            )
        })?;
    }
    Ok(())
}

/// Return the pinned SHA-256 hex CID for a curated starter model id.
pub fn expected_starter_cid_hex(id: &str) -> Option<&'static str> {
    starter_spec(id).map(|spec| spec.model.sha256)
}

/// Look up the pinned on-disk byte size of a curated starter model by its
/// verified weights CID (SHA-256 hex), used for conservative public-pool GPU
/// telemetry without trusting self-reported sizes.
pub fn curated_model_size_bytes_by_cid(cid_hex: &str) -> Option<u64> {
    STARTER_MODELS
        .iter()
        .find(|spec| spec.model.sha256.eq_ignore_ascii_case(cid_hex))
        .map(StarterModelSpec::total_bytes)
}

fn starter_spec(id: &str) -> Option<&'static StarterModelSpec> {
    STARTER_MODELS.iter().find(|spec| spec.id == id)
}

/// Same allowlist as the curated LUMEN downloads: HTTPS on 443 to
/// `huggingface.co`, `*.huggingface.co` or `*.hf.co`, without userinfo.
fn hf_download_origin(url: &reqwest::Url) -> bool {
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host == "huggingface.co" || host.ends_with(".huggingface.co") || host.ends_with(".hf.co")
}

fn validate_gguf_header(file: &mut impl Read, size: u64) -> Result<()> {
    ensure!(size >= 24, "GGUF model file is truncated");
    let mut header = [0u8; 24];
    file.read_exact(&mut header)
        .context("Invalid GGUF model header")?;
    ensure!(&header[0..4] == b"GGUF", "Invalid GGUF magic bytes");
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    ensure!(
        matches!(version, 2 | 3),
        "Unsupported GGUF version ({version})"
    );
    let mut tensor_count = [0u8; 8];
    tensor_count.copy_from_slice(&header[8..16]);
    let mut kv_count = [0u8; 8];
    kv_count.copy_from_slice(&header[16..24]);
    let tensor_count = u64::from_le_bytes(tensor_count);
    let kv_count = u64::from_le_bytes(kv_count);
    ensure!(
        tensor_count > 0 && tensor_count <= 65_536 && kv_count <= 65_536,
        "Invalid GGUF metadata counts"
    );
    Ok(())
}

fn same_inode(expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
    if !actual.is_file() || expected.len() != actual.len() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        expected.dev() == actual.dev() && expected.ino() == actual.ino()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Verify exact size, GGUF header and pinned SHA-256 of one regular file.
fn verify_starter_file(path: &Path, spec: &StarterFileSpec) -> Result<()> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("{} is missing", spec.filename))?;
    ensure!(
        meta.is_file() && meta.len() == spec.size_bytes,
        "{} has an unexpected size",
        spec.filename
    );
    let mut file = fs::File::open(path)?;
    ensure!(
        same_inode(&meta, &file.metadata()?),
        "{} changed while opening",
        spec.filename
    );
    validate_gguf_header(&mut file, meta.len())?;
    file.rewind()?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut reader = file.take(spec.size_bytes + 1);
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        hasher.update(&buffer[..count]);
    }
    ensure!(
        total == spec.size_bytes,
        "{} changed while hashing",
        spec.filename
    );
    ensure!(
        hex::encode(hasher.finish().as_ref()) == spec.sha256,
        "SHA-256 verification failed for {}",
        spec.filename
    );
    Ok(())
}

/// Bytes of this model already on disk with their exact pinned size.
fn present_bytes(dir: &Path, spec: &StarterModelSpec) -> u64 {
    spec.files()
        .filter(|file| {
            fs::symlink_metadata(dir.join(file.filename))
                .is_ok_and(|meta| meta.is_file() && meta.len() == file.size_bytes)
        })
        .map(|file| file.size_bytes)
        .sum()
}

/// Free space now on the volume holding `path` (or its nearest existing
/// ancestor); 0 when unknown. Same volume match as the private
/// `runtime_manager::detect_free_disk_bytes_for_path`, but measured fresh:
/// the cached probe predates earlier downloads.
pub fn free_disk_bytes(path: &Path) -> u64 {
    let Some(probe) = path.ancestors().find_map(|p| p.canonicalize().ok()) else {
        return 0;
    };
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter(|disk| probe.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(|disk| disk.available_space())
        .unwrap_or(0)
}

/// Why registering `spec` would rename or shadow a model the user already
/// has. The registry keys loaded models by CID, so the same weights under
/// another name would be renamed; an alias held by different content makes
/// the installed catalog fail to restore at startup.
fn registration_conflict(
    spec: &StarterModelSpec,
    cid: ModelCid,
    loaded: &[ModelCapabilities],
    installed: &[InstalledModel],
) -> Option<String> {
    if let Some(other) = loaded
        .iter()
        .find(|caps| caps.model_cid == cid && !caps.model_id.eq_ignore_ascii_case(spec.id))
    {
        return Some(format!(
            "{} is already on this device as '{}'. Use that model in Chat instead.",
            spec.name, other.model_id
        ));
    }
    let alias_taken = loaded
        .iter()
        .any(|caps| caps.model_id.eq_ignore_ascii_case(spec.id) && caps.model_cid != cid)
        || installed
            .iter()
            .any(|model| model.model_id.eq_ignore_ascii_case(spec.id) && model.model_cid != cid);
    alias_taken.then(|| format!("A different model is already installed as '{}'", spec.id))
}

/// What a starter model needs next: `download`, `needs_register` (verified
/// files without a saved registration; re-verified locally, no network),
/// `restart` (saved; loads once the engine restarts with a llama.cpp
/// worker), `loading` (saved; startup hydration is still verifying it) or
/// `ready`.
fn setup_state(installed: bool, persisted: bool, registered: bool, worker: bool) -> &'static str {
    if registered {
        "ready"
    } else if !installed {
        "download"
    } else if !persisted {
        "needs_register"
    } else if worker {
        "loading"
    } else {
        "restart"
    }
}

/// Await `fut`, checking `cancel` every [`CANCEL_POLL`] and failing with
/// `stalled` once `limit` passes without completion, so neither a silent
/// server nor a withheld response header can block Cancel.
async fn cancellable<F: std::future::Future>(
    fut: F,
    cancel: &AtomicBool,
    limit: Duration,
    stalled: &str,
) -> Result<F::Output> {
    let mut fut = std::pin::pin!(fut);
    let mut waited = Duration::ZERO;
    loop {
        ensure!(!cancel.load(Ordering::SeqCst), CANCELLED);
        match tokio::time::timeout(CANCEL_POLL, fut.as_mut()).await {
            Ok(output) => return Ok(output),
            Err(_) => {
                waited += CANCEL_POLL;
                ensure!(waited < limit, "{stalled}");
            }
        }
    }
}

fn temp_name(filename: &str) -> String {
    format!("{filename}.{}.tmp", uuid::Uuid::new_v4().simple())
}

/// Files this module may delete from `<root>/<id>/`: the pinned filenames and
/// their in-flight `.tmp` siblings. Anything else is left untouched.
fn is_owned_starter_file(spec: &StarterModelSpec, name: &str) -> bool {
    spec.files().any(|file| {
        name == file.filename
            || (name.len() > file.filename.len() + 4
                && name.starts_with(file.filename)
                && name.ends_with(".tmp"))
    })
}

struct TempFileGuard(Option<PathBuf>);
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn persist(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Remove `.tmp` leftovers of interrupted downloads from known curated
/// `<root>/<id>/` folders. Symlinks, non-starter directories, foreign files,
/// and `.tmp` files actively locked by another running daemon are untouched.
fn sweep_orphaned_temps(root: &Path) {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return;
    };
    if !root_meta.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(spec) = entry.file_name().to_str().and_then(starter_spec) else {
            continue;
        };
        if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".tmp")
                && is_owned_starter_file(spec, name)
                && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            {
                if let Ok(file) = fs::OpenOptions::new().read(true).open(&path) {
                    if file.try_lock().is_ok() {
                        let _ = fs::remove_file(&path);
                        drop(file);
                    }
                }
            }
        }
    }
}

/// Create (or tighten) a private directory, refusing symlinks or other
/// non-directories planted at the path.
fn ensure_private_real_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.is_dir(),
            "Starter model storage {} is not a regular directory",
            path.display()
        );
    }
    ensure_private_dir(path)
}

/// Delete one starter model's files, strictly inside `<root>/<id>/`.
fn delete_starter_files(root: &Path, spec: &StarterModelSpec) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) => ensure!(
            meta.is_dir(),
            "Starter model storage is not a regular directory"
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    let dir = root.join(spec.id);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    ensure!(
        meta.is_dir(),
        "Starter model folder is not a regular directory"
    );
    let canonical_root = root.canonicalize()?;
    let canonical_dir = dir.canonicalize()?;
    ensure!(
        canonical_dir.parent() == Some(canonical_root.as_path()),
        "Starter model folder escapes the managed directory"
    );
    for entry in fs::read_dir(&canonical_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_owned_starter_file(spec, name) {
            continue;
        }
        let path = canonical_dir.join(name);
        if fs::symlink_metadata(&path)?.is_file() {
            fs::remove_file(&path)
                .with_context(|| format!("Could not delete {name} from starter model storage"))?;
        }
    }
    // Only succeeds once the folder is empty; unknown files are left alone.
    let _ = fs::remove_dir(&canonical_dir);
    Ok(())
}

/// Hard-link a verified starter GGUF into the content-addressed store so the
/// registry import reuses it instead of copying multi-GB weights. Staging
/// uses a unique name so it never collides with a resumable P2P pull.
#[cfg(unix)]
fn preseed_verified_blob(
    store: &ArtifactStore,
    source: &Path,
    spec: &StarterFileSpec,
) -> Result<()> {
    let blob_id = phase_artifact_server::BlobId::from_hex(spec.sha256)
        .context("Invalid pinned starter digest")?;
    if store.get_blob_path(&blob_id).is_some() {
        return Ok(());
    }
    let resumable = store.prepare_staging_path(&blob_id)?;
    let staging = resumable.with_file_name(format!(
        "{}.starter.{}.part",
        spec.sha256,
        uuid::Uuid::new_v4().simple()
    ));
    fs::hard_link(source, &staging).context("Could not stage verified starter weights")?;
    // Verifies size + SHA-256 again, publishes atomically, and always removes
    // the staging link (never the source).
    store
        .commit_staged_blob(&staging, &blob_id, spec.size_bytes)
        .map(|_| ())
}

/// Reuse verified weights already in the content-addressed store (after a
/// Remove, or a prior pull of the same CID) instead of downloading again.
#[cfg(unix)]
fn relink_verified_blob(store: &ArtifactStore, dir: &Path, spec: &StarterFileSpec) -> Result<()> {
    let blob_id = phase_artifact_server::BlobId::from_hex(spec.sha256)
        .context("Invalid pinned starter digest")?;
    let source = store
        .get_blob_path(&blob_id)
        .context("Starter weights are not in the local content store")?;
    let tmp = dir.join(temp_name(spec.filename));
    let mut guard = TempFileGuard::new(tmp.clone());
    fs::hard_link(&source, &tmp)?;
    let lock_file = fs::OpenOptions::new().read(true).open(&tmp)?;
    lock_file
        .try_lock()
        .map_err(|_| anyhow::anyhow!("Temporary starter file is locked by another operation"))?;
    verify_starter_file(&tmp, spec)?;
    fs::rename(&tmp, dir.join(spec.filename))?;
    drop(lock_file);
    guard.persist();
    Ok(())
}

fn download_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("Too many redirects while downloading a starter model")
            } else if hf_download_origin(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("Unexpected redirect host while downloading a starter model")
            }
        }))
        .build()
        .context("Failed to create starter model HTTP client")
}

/// Hardware facts used to badge and recommend starter models.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceCapacity {
    /// Largest model this device holds locally (`recommended_max_model_bytes`;
    /// 0 when unknown).
    pub local_model_bytes: u64,
    /// Trusted-Circle GPU pool including helpers (0 without a cluster).
    pub pool_bytes: u64,
    /// Free space on the model-storage volume (0 when unknown).
    pub free_disk_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fit {
    fits_local: bool,
    fits_cluster: bool,
    fits_disk: bool,
}

fn evaluate_fit(total_bytes: u64, missing_bytes: u64, capacity: DeviceCapacity) -> Fit {
    let fits_local = capacity.local_model_bytes > 0 && total_bytes <= capacity.local_model_bytes;
    Fit {
        fits_local,
        fits_cluster: !fits_local
            && capacity.pool_bytes > capacity.local_model_bytes
            && total_bytes <= capacity.pool_bytes,
        fits_disk: capacity.free_disk_bytes == 0 || missing_bytes <= capacity.free_disk_bytes,
    }
}

/// The largest starter that fits this device (memory and disk); the smallest
/// one when nothing fits or capacity is unknown.
fn recommend(capacity: DeviceCapacity) -> &'static StarterModelSpec {
    STARTER_MODELS
        .iter()
        .filter(|spec| {
            let fit = evaluate_fit(spec.total_bytes(), spec.total_bytes(), capacity);
            fit.fits_local && fit.fits_disk
        })
        .max_by_key(|spec| spec.total_bytes())
        .or_else(|| STARTER_MODELS.iter().min_by_key(|spec| spec.total_bytes()))
        .expect("starter catalog is non-empty")
}

/// `POST /api/lucid/starter-models` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, tag = "action", rename_all = "snake_case")]
pub enum StarterAction {
    Download {
        id: String,
        #[serde(default)]
        confirm_permission: bool,
        /// When true (e.g. "Finish Setup"), verify existing local files and
        /// register them without ever opening a network download.
        #[serde(default)]
        verify_only: bool,
    },
    /// Empty struct (not unit) so `deny_unknown_fields` also rejects stray
    /// fields here; serde ignores them on internally tagged unit variants.
    Cancel {},
    Remove {
        id: String,
    },
}

impl StarterAction {
    /// Pure gate run before any disk or network effect.
    fn preflight(&self, tor_active: bool) -> Result<()> {
        ensure!(!tor_active, TOR_ERROR);
        match self {
            Self::Download {
                id,
                confirm_permission,
                verify_only,
            } => {
                ensure!(*confirm_permission || *verify_only, PERMISSION_ERROR);
                starter_spec(id).context("Unknown starter model")?;
            }
            Self::Remove { id } => {
                starter_spec(id).context("Unknown starter model")?;
            }
            Self::Cancel {} => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
struct StarterDownloadState {
    id: String,
    name: String,
    state: &'static str,
    phase: &'static str,
    downloaded_bytes: u64,
    total_bytes: u64,
    file_index: usize,
    file_count: usize,
    current_file: String,
    error: Option<String>,
}

/// Node services a completed starter download registers with.
pub struct StarterContext {
    pub registry: Arc<ModelRegistry>,
    pub node_config: Arc<NodeConfigStore>,
    pub artifact_store: Arc<ArtifactStore>,
    pub verified_model_dir: PathBuf,
    pub content_plane: Option<Arc<ContentPlane>>,
    /// A live llama.cpp worker serves imported GGUFs without a restart.
    pub local_llama_worker: bool,
}

pub struct StarterModels {
    root: PathBuf,
    ctx: StarterContext,
    download: std::sync::Mutex<Option<StarterDownloadState>>,
    cancel: std::sync::Mutex<Option<Arc<AtomicBool>>>,
    /// Serializes registration against removal.
    op_lock: tokio::sync::Mutex<()>,
}

impl StarterModels {
    /// Root the manager at `<artifact_dir>/starter-models` and sweep `.tmp`
    /// leftovers of downloads interrupted by a crash or forced quit.
    pub fn new(ctx: StarterContext) -> Self {
        let root = ctx.artifact_store.base_dir().join(STARTER_DIR_NAME);
        sweep_orphaned_temps(&root);
        Self {
            root,
            ctx,
            download: std::sync::Mutex::new(None),
            cancel: std::sync::Mutex::new(None),
            op_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn update_download(&self, apply: impl FnOnce(&mut StarterDownloadState)) {
        if let Ok(mut slot) = self.download.lock() {
            if let Some(state) = slot.as_mut() {
                // Progress updates never hide a pending Cancel.
                let cancelling = state.phase == "cancelling";
                apply(state);
                if cancelling {
                    state.phase = "cancelling";
                }
            }
        }
    }

    /// Acquire the operation lock that serializes starter downloads, removals,
    /// registrations, and startup hydration.
    pub async fn lock_operation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.op_lock.lock().await
    }

    pub async fn status(&self, capacity: DeviceCapacity) -> Value {
        let loaded = self.ctx.registry.local_models_async().await;
        let cfg = self.ctx.node_config.snapshot();
        let mut restart_required = false;
        let models = STARTER_MODELS
            .iter()
            .map(|spec| {
                let present = present_bytes(&self.root.join(spec.id), spec);
                let installed = present == spec.total_bytes();
                let registered = spec.model_cid().is_ok_and(|cid| {
                    loaded
                        .iter()
                        .any(|caps| caps.model_cid == cid && caps.model_id == spec.id)
                });
                let persisted = cfg
                    .approved_model_sources
                    .iter()
                    .any(|source| source.name == spec.id && source.source == STARTER_SOURCE);
                let setup = setup_state(
                    installed,
                    persisted,
                    registered,
                    self.ctx.local_llama_worker,
                );
                restart_required |= setup == "restart";
                let fit = evaluate_fit(
                    spec.total_bytes(),
                    spec.total_bytes().saturating_sub(present),
                    capacity,
                );
                json!({
                    "id": spec.id,
                    "name": spec.name,
                    "description": spec.description,
                    "recommended_ram_gib": spec.recommended_ram_gib,
                    "supports_vision": spec.supports_vision,
                    "total_bytes": spec.total_bytes(),
                    "file_count": spec.file_count(),
                    "installed": installed,
                    "registered": registered,
                    "setup": setup,
                    "fits_local": fit.fits_local,
                    "fits_cluster": fit.fits_cluster,
                    "fits_disk": fit.fits_disk,
                })
            })
            .collect::<Vec<_>>();
        let download = self
            .download
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .and_then(|state| serde_json::to_value(state).ok())
            .unwrap_or(Value::Null);
        json!({
            "models": models,
            "recommended_id": recommend(capacity).id,
            "download": download,
            "local_worker_active": self.ctx.local_llama_worker,
            "restart_required": restart_required,
        })
    }

    /// Apply a control action. Tor mode and missing permission fail closed
    /// before any disk or network effect.
    pub async fn apply(
        self: &Arc<Self>,
        action: StarterAction,
        tor_active: bool,
        capacity: DeviceCapacity,
    ) -> Result<()> {
        action.preflight(tor_active)?;
        match action {
            StarterAction::Download {
                id, verify_only, ..
            } => self.start_download(&id, capacity, verify_only).await,
            StarterAction::Cancel {} => {
                self.cancel();
                Ok(())
            }
            StarterAction::Remove { id } => self.remove(&id).await,
        }
    }

    /// Free space on the starter volume, measured now.
    pub async fn fresh_free_disk_bytes(&self) -> u64 {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || free_disk_bytes(&root))
            .await
            .unwrap_or(0)
    }

    async fn ensure_no_registration_conflict(&self, spec: &StarterModelSpec) -> Result<()> {
        let cid = spec.model_cid()?;
        let loaded = self.ctx.registry.local_models_async().await;
        let installed = self.ctx.registry.local_installed_async().await;
        match registration_conflict(spec, cid, &loaded, &installed) {
            Some(reason) => bail!(reason),
            None => Ok(()),
        }
    }

    async fn start_download(
        self: &Arc<Self>,
        id: &str,
        capacity: DeviceCapacity,
        verify_only: bool,
    ) -> Result<()> {
        let _op = self.op_lock.lock().await;
        let spec = starter_spec(id).context("Unknown starter model")?;
        // Fail before gigabytes move; `register` re-checks under its lock.
        self.ensure_no_registration_conflict(spec).await?;
        let missing = spec
            .total_bytes()
            .saturating_sub(present_bytes(&self.root.join(spec.id), spec));
        if verify_only && missing > 0 {
            bail!(
                "Local starter files for {} are incomplete; click Download to fetch them.",
                spec.name
            );
        }
        ensure!(
            verify_only || capacity.free_disk_bytes == 0 || missing <= capacity.free_disk_bytes,
            "Not enough free disk space for {} (needs {:.1} GB)",
            spec.name,
            missing as f64 / 1e9
        );
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut slot = self
                .download
                .lock()
                .map_err(|_| anyhow::anyhow!("Starter download state lock poisoned"))?;
            if slot.as_ref().is_some_and(|d| d.state == "downloading") {
                bail!("Another starter model download is already in progress");
            }
            *slot = Some(StarterDownloadState {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                state: "downloading",
                phase: if verify_only {
                    "verifying"
                } else {
                    "downloading"
                },
                downloaded_bytes: 0,
                total_bytes: spec.total_bytes(),
                file_index: 1,
                file_count: spec.file_count(),
                current_file: spec.model.filename.to_string(),
                error: None,
            });
        }
        if let Ok(mut slot) = self.cancel.lock() {
            *slot = Some(cancel.clone());
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let result = this.run_download(spec, &cancel, verify_only).await;
            let cancelled = cancel.load(Ordering::SeqCst);
            if let Ok(mut slot) = this.download.lock() {
                match result {
                    Ok(()) => *slot = None,
                    Err(_) if cancelled => *slot = None,
                    Err(err) => {
                        tracing::warn!(model = spec.id, error = %err, "starter model download failed");
                        if let Some(state) = slot.as_mut() {
                            state.state = "error";
                            state.error = Some(err.to_string());
                        }
                    }
                }
            }
            if let Ok(mut slot) = this.cancel.lock() {
                if slot.as_ref().is_some_and(|flag| Arc::ptr_eq(flag, &cancel)) {
                    *slot = None;
                }
            }
        });
        Ok(())
    }

    fn cancel(&self) {
        if let Ok(mut slot) = self.cancel.lock() {
            if let Some(flag) = slot.take() {
                flag.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(mut slot) = self.download.lock() {
            match slot.as_mut() {
                Some(state) if state.state == "downloading" => state.phase = "cancelling",
                Some(_) => *slot = None,
                None => {}
            }
        }
    }

    async fn run_download(
        &self,
        spec: &'static StarterModelSpec,
        cancel: &AtomicBool,
        verify_only: bool,
    ) -> Result<()> {
        ensure_private_real_dir(&self.root)?;
        let dir = self.root.join(spec.id);
        ensure_private_real_dir(&dir)?;
        let client = if verify_only {
            None
        } else {
            Some(download_client()?)
        };
        let mut completed = 0u64;
        for (index, file) in spec.files().enumerate() {
            ensure!(!cancel.load(Ordering::SeqCst), CANCELLED);
            self.update_download(|state| {
                state.phase = if verify_only {
                    "verifying"
                } else {
                    "downloading"
                };
                state.file_index = index + 1;
                state.current_file = file.filename.to_string();
                state.downloaded_bytes = completed;
            });
            self.fetch_file(client.as_ref(), &dir, file, index == 0, completed, cancel)
                .await?;
            completed += file.size_bytes;
            self.update_download(|state| state.downloaded_bytes = completed);
        }
        ensure!(!cancel.load(Ordering::SeqCst), CANCELLED);
        self.update_download(|state| state.phase = "registering");
        self.register(spec, &dir).await
    }

    async fn fetch_file(
        &self,
        client: Option<&reqwest::Client>,
        dir: &Path,
        file: &'static StarterFileSpec,
        is_model: bool,
        prior_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let final_path = dir.join(file.filename);
        // Resume: reuse a file a previous attempt already verified and committed.
        if fs::symlink_metadata(&final_path)
            .is_ok_and(|meta| meta.is_file() && meta.len() == file.size_bytes)
        {
            self.update_download(|state| state.phase = "verifying");
            let path = final_path.clone();
            if tokio::task::spawn_blocking(move || verify_starter_file(&path, file))
                .await
                .is_ok_and(|verified| verified.is_ok())
            {
                return Ok(());
            }
        }
        #[cfg(unix)]
        if is_model {
            let store = self.ctx.artifact_store.clone();
            let dir = dir.to_path_buf();
            self.update_download(|state| state.phase = "verifying");
            if tokio::task::spawn_blocking(move || relink_verified_blob(&store, &dir, file))
                .await
                .is_ok_and(|relinked| relinked.is_ok())
            {
                return Ok(());
            }
        }
        #[cfg(not(unix))]
        let _ = is_model;
        let Some(client) = client else {
            bail!(
                "Local file {} failed SHA-256 verification; click Download to re-fetch.",
                file.filename
            );
        };
        // A Cancel raised during local verification must not open a request.
        ensure!(!cancel.load(Ordering::SeqCst), CANCELLED);
        self.update_download(|state| state.phase = "downloading");
        self.download_file(client, dir, file, prior_bytes, cancel)
            .await
    }

    async fn download_file(
        &self,
        client: &reqwest::Client,
        dir: &Path,
        file: &'static StarterFileSpec,
        prior_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let url = reqwest::Url::parse(file.url).context("Invalid starter model URL")?;
        ensure!(
            hf_download_origin(&url),
            "Starter model URL is not on an allowed Hugging Face origin"
        );
        let response = cancellable(
            client.get(url).send(),
            cancel,
            STALL_TIMEOUT,
            &format!("Hugging Face did not respond for {}", file.filename),
        )
        .await?
        .with_context(|| format!("Could not reach Hugging Face for {}", file.filename))?;
        ensure!(
            response.status().is_success(),
            "Hugging Face returned HTTP {} for {}",
            response.status(),
            file.filename
        );
        if let Some(length) = response.content_length() {
            ensure!(
                length == file.size_bytes,
                "Hugging Face reported an unexpected size for {}",
                file.filename
            );
        }

        let tmp_path = dir.join(temp_name(file.filename));
        let mut guard = TempFileGuard::new(tmp_path.clone());
        let mut out = {
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options
                .open(&tmp_path)
                .context("Failed to create temporary starter model file")?;
            file.try_lock().map_err(|_| {
                anyhow::anyhow!("Temporary starter model file is locked by another task")
            })?;
            file
        };

        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut written = 0u64;
        let mut last_reported = 0u64;
        let stalled = format!("Download stalled for {}", file.filename);
        let mut stream = response.bytes_stream();
        loop {
            // Cancel and a silent connection are noticed even when no bytes arrive.
            let next = cancellable(stream.next(), cancel, STALL_TIMEOUT, &stalled).await?;
            let Some(chunk) = next else {
                break;
            };
            let chunk =
                chunk.with_context(|| format!("Download interrupted for {}", file.filename))?;
            written = written
                .checked_add(chunk.len() as u64)
                .context("Downloaded file size overflow")?;
            ensure!(
                written <= file.size_bytes,
                "Downloaded file {} exceeded its pinned size",
                file.filename
            );
            out.write_all(&chunk)
                .with_context(|| format!("Disk write failed for {}", file.filename))?;
            hasher.update(&chunk);
            if written - last_reported >= PROGRESS_STEP_BYTES {
                last_reported = written;
                self.update_download(|state| {
                    state.downloaded_bytes = prior_bytes.saturating_add(written)
                });
            }
        }
        ensure!(!cancel.load(Ordering::SeqCst), CANCELLED);
        ensure!(
            written == file.size_bytes,
            "Incomplete download for {} ({written} / {} bytes)",
            file.filename,
            file.size_bytes
        );
        self.update_download(|state| {
            state.phase = "verifying";
            state.downloaded_bytes = prior_bytes.saturating_add(written);
        });
        ensure!(
            hex::encode(hasher.finish().as_ref()) == file.sha256,
            "SHA-256 verification failed for {}",
            file.filename
        );
        out.sync_all()
            .context("Failed to flush downloaded starter model")?;
        #[cfg(not(unix))]
        drop(out);

        let header_path = tmp_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut f = fs::File::open(&header_path)?;
            let len = f.metadata()?.len();
            validate_gguf_header(&mut f, len)
        })
        .await??;

        fs::rename(&tmp_path, dir.join(file.filename))
            .context("Failed to commit downloaded starter model")?;
        #[cfg(unix)]
        drop(out);
        guard.persist();
        Ok(())
    }

    /// Persist the verified model for startup hydration and, with a live
    /// llama.cpp worker, hot-import it so Chat can use it immediately.
    async fn register(&self, spec: &'static StarterModelSpec, dir: &Path) -> Result<()> {
        let _op = self.op_lock.lock().await;
        self.ensure_no_registration_conflict(spec).await?;
        let cid = spec.model_cid()?;
        let dir = dir.canonicalize()?;
        let model_path = dir.join(spec.model.filename).canonicalize()?;
        let mmproj_path = spec
            .mmproj
            .map(|file| dir.join(file.filename).canonicalize())
            .transpose()?;

        #[cfg(unix)]
        {
            let store = self.ctx.artifact_store.clone();
            let source = model_path.clone();
            let file = &spec.model;
            match tokio::task::spawn_blocking(move || preseed_verified_blob(&store, &source, file))
                .await
            {
                Ok(Ok(())) => {}
                // The import below still works; it copies instead of linking.
                Ok(Err(err)) => {
                    tracing::warn!(model = spec.id, error = %err, "starter weights not pre-linked into the content store")
                }
                Err(err) => {
                    tracing::warn!(model = spec.id, error = %err, "starter pre-link task failed")
                }
            }
        }

        let mut prior_source = None;
        let mut added_local = false;
        {
            let _mutations = self.ctx.node_config.lock_mutations().await;
            self.ctx
                .node_config
                .update(|cfg| {
                    ensure!(
                        !cfg.approved_model_sources.iter().any(|source| {
                            source.name.eq_ignore_ascii_case(spec.id)
                                && source.source != STARTER_SOURCE
                        }),
                        "Another local model is already approved as '{}'",
                        spec.id
                    );
                    prior_source = cfg
                        .approved_model_sources
                        .iter()
                        .find(|source| source.name == spec.id && source.source == STARTER_SOURCE)
                        .cloned();
                    cfg.approved_model_sources.retain(|source| {
                        !(source.name == spec.id && source.source == STARTER_SOURCE)
                    });
                    cfg.approved_model_sources.push(ApprovedModelSource {
                        name: spec.id.to_string(),
                        path: model_path.clone(),
                        source: STARTER_SOURCE.to_string(),
                        mmproj_path: mmproj_path.clone(),
                    });
                    added_local = !cfg.approved_local_models.iter().any(|m| m == spec.id);
                    if added_local {
                        cfg.approved_local_models.push(spec.id.to_string());
                    }
                    Ok(())
                })
                .with_context(|| format!("Could not save {} to node settings", spec.name))?;
        }

        if !self.ctx.local_llama_worker {
            // Auto mode boots the llama.cpp worker for approved sources on the
            // next start; `status()` reports `setup: "restart"`.
            return Ok(());
        }
        let context_length = self
            .ctx
            .content_plane
            .as_ref()
            .and_then(|plane| plane.local_context_length())
            .unwrap_or(STARTER_CONTEXT_LENGTH);
        let imported = self
            .ctx
            .registry
            .import_verified_gguf_file(
                self.ctx.artifact_store.clone(),
                dir,
                model_path,
                mmproj_path,
                self.ctx.verified_model_dir.clone(),
                spec.id,
                context_length,
                1,
                "llama.cpp",
            )
            .await;
        let outcome = match imported {
            Ok(caps) if caps.model_cid == cid => Ok(()),
            Ok(caps) => {
                // The weights changed on disk after verification: undo it.
                if let Err(err) = self.ctx.registry.withdraw(&caps.model_cid).await {
                    tracing::warn!(model = spec.id, error = %err, "could not withdraw mismatched starter import");
                }
                if let Err(err) = self.ctx.registry.withdraw_installed_content(spec.id).await {
                    tracing::warn!(model = spec.id, error = %err, "could not withdraw mismatched starter content");
                }
                Err(anyhow::anyhow!(
                    "{} changed on disk after verification and was not added",
                    spec.name
                ))
            }
            Err(err) => Err(err.context(format!(
                "{} was downloaded and verified but could not be added to the local catalog",
                spec.name
            ))),
        };
        if let Err(err) = outcome {
            // Never leave a source that startup hydration would trip over.
            self.rollback_registration(spec, prior_source, added_local)
                .await;
            return Err(err);
        }
        if let Some(plane) = &self.ctx.content_plane {
            if let Err(err) = plane.persist_installed_catalog().await {
                tracing::warn!(model = spec.id, error = %err, "could not checkpoint installed catalog after starter import");
            }
        }
        tracing::info!(model = spec.id, "starter model verified and registered");
        Ok(())
    }

    async fn rollback_registration(
        &self,
        spec: &StarterModelSpec,
        prior_source: Option<ApprovedModelSource>,
        added_local: bool,
    ) {
        let _mutations = self.ctx.node_config.lock_mutations().await;
        if let Err(err) = self.ctx.node_config.update(|cfg| {
            cfg.approved_model_sources
                .retain(|source| !(source.name == spec.id && source.source == STARTER_SOURCE));
            if let Some(prior) = prior_source {
                cfg.approved_model_sources.push(prior);
            }
            if added_local {
                cfg.approved_local_models.retain(|model| model != spec.id);
            }
            Ok(())
        }) {
            tracing::warn!(model = spec.id, error = %err, "could not roll back starter registration");
        }
    }

    async fn remove(&self, id: &str) -> Result<()> {
        self.remove_spec(starter_spec(id).context("Unknown starter model")?)
            .await
    }

    /// Unregister the model and delete its files, strictly inside
    /// `<artifact_dir>/starter-models/<id>/`.
    async fn remove_spec(&self, spec: &'static StarterModelSpec) -> Result<()> {
        let _op = self.op_lock.lock().await;
        if let Ok(slot) = self.download.lock() {
            ensure!(
                !slot
                    .as_ref()
                    .is_some_and(|d| d.id == spec.id && d.state == "downloading"),
                "Cancel the {} download before removing it",
                spec.name
            );
        }
        ensure!(
            !self
                .ctx
                .node_config
                .snapshot()
                .approved_provide_models
                .iter()
                .any(|model| model.eq_ignore_ascii_case(spec.id)),
            "Stop sharing {} before removing it",
            spec.name
        );

        let cid = spec.model_cid()?;
        let registry = &self.ctx.registry;
        if registry
            .local_models_async()
            .await
            .iter()
            .any(|caps| caps.model_cid == cid && caps.model_id == spec.id)
        {
            registry.withdraw(&cid).await?;
        }
        if registry
            .local_installed_async()
            .await
            .iter()
            .any(|installed| installed.model_cid == cid && installed.model_id == spec.id)
        {
            registry.withdraw_installed_content(spec.id).await?;
            if let Some(plane) = &self.ctx.content_plane {
                if let Err(err) = plane.persist_installed_catalog().await {
                    tracing::warn!(model = spec.id, error = %err, "could not checkpoint installed catalog after starter removal");
                }
            }
        }

        {
            let _mutations = self.ctx.node_config.lock_mutations().await;
            self.ctx
                .node_config
                .update(|cfg| {
                    let before = cfg.approved_model_sources.len();
                    cfg.approved_model_sources.retain(|source| {
                        !(source.name == spec.id && source.source == STARTER_SOURCE)
                    });
                    if cfg.approved_model_sources.len() != before {
                        cfg.approved_local_models.retain(|model| model != spec.id);
                    }
                    Ok(())
                })
                .with_context(|| format!("Could not update node settings for {}", spec.name))?;
        }

        let root = self.root.clone();
        tokio::task::spawn_blocking(move || delete_starter_files(&root, spec)).await??;
        if let Ok(mut slot) = self.download.lock() {
            if slot
                .as_ref()
                .is_some_and(|d| d.id == spec.id && d.state != "downloading")
            {
                *slot = None;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gguf_bytes(payload_len: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GGUF");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&7u64.to_le_bytes());
        bytes.extend_from_slice(&5u64.to_le_bytes());
        bytes.resize(24 + payload_len, 0xA5);
        bytes
    }

    fn file_spec_for(bytes: &[u8], filename: &'static str) -> StarterFileSpec {
        let digest = hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
        StarterFileSpec {
            filename,
            url: "https://huggingface.co/test/resolve/main/model.gguf",
            size_bytes: bytes.len() as u64,
            sha256: Box::leak(digest.into_boxed_str()),
        }
    }

    #[test]
    fn catalog_pins_are_well_formed_unique_and_origin_gated() {
        assert_eq!(STARTER_MODELS.len(), 4);
        let mut ids = std::collections::HashSet::new();
        let mut previous_total = 0;
        for spec in STARTER_MODELS {
            assert!(ids.insert(spec.id), "duplicate id {}", spec.id);
            assert_eq!(
                crate::registry::normalize_model_alias(spec.id).unwrap(),
                spec.id,
                "id must already be a normalized registry alias"
            );
            assert!(spec.supports_vision && spec.mmproj.is_some());
            assert!(
                spec.total_bytes() > previous_total,
                "catalog sorted by size"
            );
            previous_total = spec.total_bytes();
            assert!(spec.model_cid().is_ok());
            for file in spec.files() {
                assert!(file.size_bytes > 0);
                assert_eq!(file.sha256.len(), 64);
                assert!(file
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
                assert!(file.filename.ends_with(".gguf"));
                assert!(!file.filename.contains('/') && !file.filename.contains(".."));
                let url = reqwest::Url::parse(file.url).unwrap();
                assert!(hf_download_origin(&url), "disallowed url {}", file.url);
                assert!(url
                    .path()
                    .ends_with(&format!("/resolve/main/{}", file.filename)));
            }
            let mmproj = spec.mmproj.unwrap();
            let stem = mmproj.filename.trim_end_matches(".gguf");
            assert!(crate::runtime_manager::is_mmproj_filename(stem));
            let model_stem = spec.model.filename.trim_end_matches(".gguf");
            assert!(!crate::runtime_manager::is_mmproj_filename(model_stem));
            assert_ne!(spec.model.sha256, mmproj.sha256);
        }
        // Guard against silent drift of the Day-0 default pin.
        let gemma = starter_spec("gemma-3-4b-it").unwrap();
        assert_eq!(gemma.model.size_bytes, 2_489_757_856);
        assert_eq!(
            gemma.model.sha256,
            "882e8d2db44dc554fb0ea5077cb7e4bc49e7342a1f0da57901c0802ea21a0863"
        );
        assert_eq!(gemma.total_bytes(), 2_489_757_856 + 851_251_104);
        assert!(starter_spec("../etc").is_none());
    }

    #[test]
    fn origin_allowlist_is_https_hugging_face_only() {
        let ok = |u: &str| hf_download_origin(&reqwest::Url::parse(u).unwrap());
        assert!(ok("https://huggingface.co/a/b"));
        assert!(ok("https://cdn-lfs.huggingface.co/blob"));
        assert!(ok("https://cas-bridge.xethub.hf.co/xet-bridge-us/blob"));
        assert!(!ok("http://huggingface.co/a"));
        assert!(!ok("https://huggingface.co:8443/a"));
        assert!(!ok("https://user:pw@huggingface.co/a"));
        assert!(!ok("https://user@huggingface.co/a"));
        assert!(!ok("https://huggingface.co.evil.com/a"));
        assert!(!ok("https://evilhf.co/a"));
        assert!(!ok("https://evilhuggingface.co/a"));
        assert!(!ok("https://hf.co/a"));
        assert!(!ok("https://127.0.0.1/a"));
    }

    #[test]
    fn gguf_header_checks_accept_v2_v3_and_reject_malformed() {
        let valid = gguf_bytes(0);
        assert!(validate_gguf_header(&mut &valid[..], valid.len() as u64).is_ok());
        let mut v2 = valid.clone();
        v2[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert!(validate_gguf_header(&mut &v2[..], v2.len() as u64).is_ok());

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(validate_gguf_header(&mut &bad_magic[..], 24).is_err());
        let mut bad_version = valid.clone();
        bad_version[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(validate_gguf_header(&mut &bad_version[..], 24).is_err());
        let mut no_tensors = valid.clone();
        no_tensors[8..16].copy_from_slice(&0u64.to_le_bytes());
        assert!(validate_gguf_header(&mut &no_tensors[..], 24).is_err());
        let mut huge_kv = valid.clone();
        huge_kv[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(validate_gguf_header(&mut &huge_kv[..], 24).is_err());
        assert!(validate_gguf_header(&mut &valid[..12], 12).is_err());
    }

    #[test]
    fn verify_starter_file_requires_exact_size_digest_and_header() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = gguf_bytes(4096);
        let spec = file_spec_for(&bytes, "model.gguf");
        let path = dir.path().join("model.gguf");
        fs::write(&path, &bytes).unwrap();
        assert!(verify_starter_file(&path, &spec).is_ok());

        let mut tampered = bytes.clone();
        *tampered.last_mut().unwrap() ^= 0xFF;
        fs::write(&path, &tampered).unwrap();
        assert!(verify_starter_file(&path, &spec).is_err());

        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(verify_starter_file(&path, &spec).is_err());

        let mut not_gguf = bytes.clone();
        not_gguf[0] = b'Z';
        let wrong_header = file_spec_for(&not_gguf, "model.gguf");
        fs::write(&path, &not_gguf).unwrap();
        assert!(verify_starter_file(&path, &wrong_header).is_err());

        #[cfg(unix)]
        {
            let target = dir.path().join("target.gguf");
            fs::write(&target, &bytes).unwrap();
            let link = dir.path().join("link.gguf");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(
                verify_starter_file(&link, &spec).is_err(),
                "symlinks rejected"
            );
        }
    }

    #[test]
    fn download_requires_permission_and_everything_fails_closed_in_tor() {
        let unconfirmed: StarterAction =
            serde_json::from_value(json!({"action":"download","id":"gemma-3-4b-it"})).unwrap();
        assert!(unconfirmed.preflight(false).is_err());
        let confirmed: StarterAction = serde_json::from_value(
            json!({"action":"download","id":"gemma-3-4b-it","confirm_permission":true}),
        )
        .unwrap();
        assert!(confirmed.preflight(false).is_ok());
        assert!(confirmed.preflight(true).is_err());

        let unknown: StarterAction = serde_json::from_value(
            json!({"action":"download","id":"llama-evil","confirm_permission":true}),
        )
        .unwrap();
        assert!(unknown.preflight(false).is_err());

        let cancel: StarterAction = serde_json::from_value(json!({"action":"cancel"})).unwrap();
        assert!(cancel.preflight(false).is_ok());
        assert!(cancel.preflight(true).is_err());
        let remove: StarterAction =
            serde_json::from_value(json!({"action":"remove","id":"gemma-4-12b-it"})).unwrap();
        assert!(remove.preflight(false).is_ok());
        assert!(remove.preflight(true).is_err());
        let traversal: StarterAction =
            serde_json::from_value(json!({"action":"remove","id":"../verified-models"})).unwrap();
        assert!(traversal.preflight(false).is_err());

        // Callers cannot smuggle URLs, paths or digests.
        for body in [
            json!({"action":"download","id":"gemma-3-4b-it","confirm_permission":true,"url":"https://evil.example/x.gguf"}),
            json!({"action":"remove","id":"gemma-3-4b-it","path":"/etc"}),
            json!({"action":"cancel","id":"x"}),
            json!({"action":"install"}),
        ] {
            assert!(serde_json::from_value::<StarterAction>(body).is_err());
        }
    }

    #[test]
    fn remove_deletes_only_owned_files_inside_the_model_folder() {
        let root = tempfile::tempdir().unwrap();
        let spec = starter_spec("gemma-3-4b-it").unwrap();
        let dir = root.path().join(spec.id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(spec.model.filename), b"weights").unwrap();
        fs::write(dir.join("mmproj-model-f16.gguf"), b"projector").unwrap();
        fs::write(dir.join("mmproj-model-f16.gguf.0123abcd.tmp"), b"partial").unwrap();
        fs::write(dir.join("notes.txt"), b"user file").unwrap();
        let sibling = root.path().join("gemma-4-12b-it");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("gemma-4-12b-it-Q4_K_M.gguf"), b"other").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join(spec.model.filename);
        fs::write(&outside_file, b"outside").unwrap();

        delete_starter_files(root.path(), spec).unwrap();
        assert!(!dir.join(spec.model.filename).exists());
        assert!(!dir.join("mmproj-model-f16.gguf").exists());
        assert!(!dir.join("mmproj-model-f16.gguf.0123abcd.tmp").exists());
        assert!(dir.join("notes.txt").exists(), "unknown files are kept");
        assert!(dir.exists(), "non-empty folder is kept");
        assert!(sibling.join("gemma-4-12b-it-Q4_K_M.gguf").exists());
        assert!(outside_file.exists());

        fs::remove_file(dir.join("notes.txt")).unwrap();
        delete_starter_files(root.path(), spec).unwrap();
        assert!(!dir.exists(), "empty folder is removed");
        // Removing an absent model is a no-op.
        delete_starter_files(root.path(), spec).unwrap();

        assert!(is_owned_starter_file(spec, "gemma-3-4b-it-Q4_K_M.gguf"));
        assert!(!is_owned_starter_file(spec, ".tmp"));
        assert!(!is_owned_starter_file(
            spec,
            "gemma-3-4b-it-Q4_K_M.gguf.txt"
        ));
        assert!(!is_owned_starter_file(spec, "other.gguf.tmp"));
    }

    #[cfg(unix)]
    #[test]
    fn remove_never_follows_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let spec = starter_spec("gemma-3-4b-it").unwrap();
        let victim_file = victim.path().join(spec.model.filename);
        fs::write(&victim_file, b"victim").unwrap();

        // A symlinked model folder is refused outright.
        std::os::unix::fs::symlink(victim.path(), root.path().join(spec.id)).unwrap();
        assert!(delete_starter_files(root.path(), spec).is_err());
        assert!(victim_file.exists());
        fs::remove_file(root.path().join(spec.id)).unwrap();

        // A symlink named like an owned file is not deleted or followed.
        let dir = root.path().join(spec.id);
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&victim_file, dir.join(spec.model.filename)).unwrap();
        delete_starter_files(root.path(), spec).unwrap();
        assert!(victim_file.exists());
        assert!(fs::symlink_metadata(dir.join(spec.model.filename)).is_ok());

        // Planted symlinks at the storage paths are refused before chmod/create.
        let planted = tempfile::tempdir().unwrap();
        let link = planted.path().join("starter-models");
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        assert!(ensure_private_real_dir(&link).is_err());

        // A symlinked starter root is refused on delete too, even when the
        // folder it points at holds a matching `<id>/` with owned names.
        let elsewhere = victim.path().join(spec.id);
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join(spec.model.filename), b"victim").unwrap();
        assert!(delete_starter_files(&link, spec).is_err());
        assert!(elsewhere.join(spec.model.filename).exists());
    }

    #[test]
    fn startup_sweep_removes_only_orphaned_temps() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gemma-3-4b-it");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("gemma-3-4b-it-Q4_K_M.gguf.abc.tmp"), b"partial").unwrap();
        fs::write(dir.join("gemma-3-4b-it-Q4_K_M.gguf"), b"complete").unwrap();
        fs::create_dir_all(dir.join("nested.tmp")).unwrap();
        fs::write(root.path().join("top.tmp"), b"not in a model folder").unwrap();
        #[cfg(unix)]
        let outside = {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("keep.tmp"), b"outside").unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
            outside
        };

        sweep_orphaned_temps(root.path());
        assert!(!dir.join("gemma-3-4b-it-Q4_K_M.gguf.abc.tmp").exists());
        assert!(dir.join("gemma-3-4b-it-Q4_K_M.gguf").exists());
        assert!(dir.join("nested.tmp").is_dir());
        assert!(root.path().join("top.tmp").exists());
        #[cfg(unix)]
        assert!(outside.path().join("keep.tmp").exists());
        // Missing root is a no-op.
        sweep_orphaned_temps(&root.path().join("absent"));
    }

    #[test]
    fn temp_guard_removes_uncommitted_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(temp_name("model.gguf"));
        assert!(is_owned_starter_file(
            starter_spec("gemma-4-12b-it").unwrap(),
            &temp_name("gemma-4-12b-it-Q4_K_M.gguf")
        ));
        fs::write(&tmp, b"partial").unwrap();
        drop(TempFileGuard::new(tmp.clone()));
        assert!(!tmp.exists());
        fs::write(&tmp, b"complete").unwrap();
        let mut kept = TempFileGuard::new(tmp.clone());
        kept.persist();
        drop(kept);
        assert!(tmp.exists());
    }

    /// Every starter this code recommends for a computer is still offered by
    /// the registry on that computer: the fit limit never withholds it.
    #[tokio::test]
    async fn every_recommended_starter_is_offered_on_its_hardware() {
        const GIB: u64 = 1 << 30;
        // (name, backend, system memory GiB, memory per card GiB, cards)
        let profiles: [(&str, &str, u64, Option<u64>, u32); 12] = [
            ("8 GB Mac", "metal", 8, None, 1),
            ("16 GB Mac", "metal", 16, None, 1),
            ("24 GB Mac", "metal", 24, None, 1),
            ("32 GB Mac", "metal", 32, None, 1),
            ("36 GB Mac", "metal", 36, None, 1),
            ("64 GB Mac", "metal", 64, None, 1),
            ("8 GB GPU", "cuda", 16, Some(8), 1),
            ("12 GB GPU", "cuda", 32, Some(12), 1),
            ("16 GB GPU", "vulkan", 32, Some(16), 1),
            ("24 GB GPU", "cuda", 64, Some(24), 1),
            ("16 GB CPU", "cpu", 16, None, 0),
            ("32 GB CPU", "cpu", 32, None, 0),
        ];
        for (index, (name, backend, memory_gib, vram_gib, gpu_count)) in
            profiles.into_iter().enumerate()
        {
            let memory = memory_gib * GIB;
            let vram = vram_gib.map(|gib| gib * GIB);
            // The same figure `probe_hardware_blocking` reports as
            // `recommended_max_model_bytes`.
            let recommended_max = match backend {
                "metal" => (memory as f64 * 0.65) as u64,
                "cuda" | "vulkan" => vram
                    .map(|v| (v as f64 * 0.80) as u64)
                    .unwrap_or((memory as f64 * 0.50) as u64),
                _ => (memory as f64 * 0.50) as u64,
            };
            let limit = crate::registry::local_fit_limit_bytes(memory, backend, vram, gpu_count);
            // Control: the check is on for every Mac profile, so the loop
            // below does test the limit there.
            assert_eq!(limit > 0, backend == "metal", "{name}");
            if limit > 0 {
                let registry = crate::registry::ModelRegistry::new(
                    phase_identity::NodeIdentity::generate(),
                    std::sync::Arc::new(NullDht),
                );
                registry.set_local_fit_limit(limit).await;
                let cid = crate::registry::ModelCid([0xEE; 32]);
                registry
                    .register_installed_content_for_tests("one-byte-over", cid, limit + 1)
                    .await
                    .unwrap();
                assert!(
                    registry.local_unfit_reason(&cid).await.is_some(),
                    "{name}: control: a file one byte over the limit is withheld"
                );
            }
            for (disk_index, free_disk_bytes) in [0, 500 * GIB].into_iter().enumerate() {
                let pick = recommend(DeviceCapacity {
                    local_model_bytes: recommended_max,
                    pool_bytes: 0,
                    free_disk_bytes,
                });
                let registry = crate::registry::ModelRegistry::new(
                    phase_identity::NodeIdentity::generate(),
                    std::sync::Arc::new(NullDht),
                );
                registry.set_local_fit_limit(limit).await;
                let cid = crate::registry::ModelCid([(index * 2 + disk_index) as u8 + 1; 32]);
                registry
                    .register_installed_content_for_tests(pick.id, cid, pick.total_bytes())
                    .await
                    .unwrap();
                assert_eq!(
                    registry.local_unfit_reason(&cid).await,
                    None,
                    "{name}: recommended starter {} ({} bytes) is withheld under the {limit} byte limit",
                    pick.id,
                    pick.total_bytes()
                );
            }
        }
    }

    #[test]
    fn fit_badges_and_recommendation_follow_device_capacity() {
        const GIB: u64 = 1 << 30;
        let cap = |local: u64, pool: u64, disk: u64| DeviceCapacity {
            local_model_bytes: local * GIB,
            pool_bytes: pool * GIB,
            free_disk_bytes: disk * GIB,
        };
        assert_eq!(recommend(cap(5, 0, 500)).id, "gemma-3-4b-it");
        assert_eq!(recommend(cap(11, 0, 500)).id, "gemma-4-12b-it");
        assert_eq!(recommend(cap(20, 0, 500)).id, "gemma-4-26b-a4b");
        assert_eq!(recommend(cap(40, 0, 500)).id, "qwen3.6-35b-a3b");
        // Unknown capacity or nothing fitting falls back to the smallest.
        assert_eq!(recommend(DeviceCapacity::default()).id, "gemma-3-4b-it");
        assert_eq!(recommend(cap(1, 0, 500)).id, "gemma-3-4b-it");
        // Disk is part of the recommendation.
        assert_eq!(recommend(cap(40, 0, 10)).id, "gemma-4-12b-it");

        let qwen = starter_spec("qwen3.6-35b-a3b").unwrap();
        let alone = evaluate_fit(qwen.total_bytes(), qwen.total_bytes(), cap(11, 0, 500));
        assert!(!alone.fits_local && !alone.fits_cluster && alone.fits_disk);
        let clustered = evaluate_fit(qwen.total_bytes(), qwen.total_bytes(), cap(11, 48, 500));
        assert!(!clustered.fits_local && clustered.fits_cluster);
        let local = evaluate_fit(qwen.total_bytes(), qwen.total_bytes(), cap(40, 48, 500));
        assert!(local.fits_local && !local.fits_cluster);
        let partial = evaluate_fit(qwen.total_bytes(), 2 * GIB, cap(40, 0, 3));
        assert!(partial.fits_disk, "only missing bytes count against disk");
        assert!(!evaluate_fit(qwen.total_bytes(), qwen.total_bytes(), cap(40, 0, 3)).fits_disk);
    }

    struct NullDht;
    #[async_trait::async_trait]
    impl crate::registry::DhtTransport for NullDht {
        async fn put_record(&self, _key: Vec<u8>, _value: Vec<u8>) -> Result<()> {
            Ok(())
        }
        async fn get_record(&self, _key: Vec<u8>) -> Result<Vec<Vec<u8>>> {
            Ok(Vec::new())
        }
    }

    struct Harness {
        _temp: tempfile::TempDir,
        artifacts: PathBuf,
        verified: PathBuf,
        node_config: Arc<NodeConfigStore>,
        registry: Arc<ModelRegistry>,
        starters: Arc<StarterModels>,
    }

    fn harness(local_llama_worker: bool) -> Harness {
        let temp = tempfile::tempdir().unwrap();
        let artifacts = temp.path().join("artifacts");
        let verified = artifacts.join("verified-models");
        let node_config =
            NodeConfigStore::load_or_default(Some(temp.path().join("node.toml"))).unwrap();
        let registry = Arc::new(ModelRegistry::new(
            phase_identity::NodeIdentity::generate(),
            Arc::new(NullDht),
        ));
        let starters = Arc::new(StarterModels::new(StarterContext {
            registry: registry.clone(),
            node_config: node_config.clone(),
            artifact_store: Arc::new(ArtifactStore::new(artifacts.clone()).unwrap()),
            verified_model_dir: verified.clone(),
            content_plane: None,
            local_llama_worker,
        }));
        Harness {
            _temp: temp,
            artifacts,
            verified,
            node_config,
            registry,
            starters,
        }
    }

    /// A test-only spec whose pins match locally generated GGUF bytes, written
    /// as if a download had completed.
    fn installed_fake(h: &Harness, id: &'static str) -> &'static StarterModelSpec {
        let model = gguf_bytes(16 * 1024);
        let mut projector = gguf_bytes(2048);
        projector[30] = 0x11;
        let spec: &'static StarterModelSpec = Box::leak(Box::new(StarterModelSpec {
            id,
            name: "Fake Starter",
            description: "test",
            recommended_ram_gib: 1,
            supports_vision: true,
            model: file_spec_for(&model, "fake-Q4_K_M.gguf"),
            mmproj: Some(file_spec_for(&projector, "mmproj-F16.gguf")),
        }));
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(spec.model.filename), &model).unwrap();
        fs::write(dir.join("mmproj-F16.gguf"), &projector).unwrap();
        for file in spec.files() {
            verify_starter_file(&dir.join(file.filename), file).unwrap();
        }
        spec
    }

    #[tokio::test]
    async fn completed_download_hot_imports_with_vision_and_remove_unregisters() {
        let h = harness(true);
        let spec = installed_fake(&h, "fake-starter");
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        h.starters.register(spec, &dir).await.unwrap();

        let cid = spec.model_cid().unwrap();
        let loaded = h.registry.local_models_async().await;
        let caps = loaded
            .iter()
            .find(|caps| caps.model_id == spec.id)
            .expect("hot-imported without restart");
        assert_eq!(caps.model_cid, cid, "registry CID is the pinned SHA-256");
        assert!(caps.supports_vision(), "companion mmproj enables vision");
        assert!(h
            .verified
            .join(format!("{}.mmproj.gguf", cid.to_hex()))
            .exists());
        let cfg = h.node_config.snapshot();
        let source = cfg
            .approved_model_sources
            .iter()
            .find(|source| source.name == spec.id)
            .expect("persisted for startup hydration");
        assert_eq!(source.source, STARTER_SOURCE);
        assert!(source.mmproj_path.is_some());
        assert!(cfg.approved_local_models.iter().any(|m| m == spec.id));
        assert!(
            !cfg.approved_provide_models.iter().any(|m| m == spec.id),
            "downloading never opts into providing"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let blob = h
                .starters
                .ctx
                .artifact_store
                .get_blob_path(&phase_artifact_server::BlobId::from_hex(spec.model.sha256).unwrap())
                .expect("weights published to the content store");
            assert_eq!(
                fs::metadata(&blob).unwrap().ino(),
                fs::metadata(dir.join(spec.model.filename)).unwrap().ino(),
                "import shares the downloaded inode instead of copying"
            );
        }
        // Registering again is idempotent.
        h.starters.register(spec, &dir).await.unwrap();
        assert_eq!(
            h.node_config
                .snapshot()
                .approved_model_sources
                .iter()
                .filter(|source| source.name == spec.id)
                .count(),
            1
        );

        // Sharing must be stopped before removal.
        h.node_config
            .update(|cfg| {
                cfg.approved_provide_models.push(spec.id.to_string());
                Ok(())
            })
            .unwrap();
        assert!(h.starters.remove_spec(spec).await.is_err());
        assert!(dir.join(spec.model.filename).exists());
        h.node_config
            .update(|cfg| {
                cfg.approved_provide_models.clear();
                Ok(())
            })
            .unwrap();

        let keep = h.artifacts.join(STARTER_DIR_NAME).join("keep.gguf");
        fs::write(&keep, b"unrelated").unwrap();
        h.starters.remove_spec(spec).await.unwrap();
        assert!(!h
            .registry
            .local_models_async()
            .await
            .iter()
            .any(|caps| caps.model_id == spec.id));
        assert!(!h
            .registry
            .local_installed_async()
            .await
            .iter()
            .any(|installed| installed.model_id == spec.id));
        let cfg = h.node_config.snapshot();
        assert!(!cfg
            .approved_model_sources
            .iter()
            .any(|source| source.name == spec.id));
        assert!(!cfg.approved_local_models.iter().any(|m| m == spec.id));
        assert!(!dir.exists(), "starter folder deleted");
        assert!(keep.exists(), "nothing outside <id>/ is touched");
    }

    #[tokio::test]
    async fn without_a_live_worker_the_model_is_persisted_for_restart_only() {
        let h = harness(false);
        let spec = installed_fake(&h, "fake-consume-only");
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        h.starters.register(spec, &dir).await.unwrap();
        assert!(
            h.registry.local_models_async().await.is_empty(),
            "consume-only nodes never advertise a model they cannot serve"
        );
        assert!(h
            .node_config
            .snapshot()
            .approved_model_sources
            .iter()
            .any(|source| source.name == spec.id && source.source == STARTER_SOURCE));
    }

    #[tokio::test]
    async fn registration_refuses_to_shadow_a_users_own_approved_model() {
        let h = harness(true);
        let spec = installed_fake(&h, "fake-shadow");
        h.node_config
            .update(|cfg| {
                cfg.approved_model_sources.push(ApprovedModelSource {
                    name: spec.id.to_string(),
                    path: h.artifacts.join("users-own-models").join("own.gguf"),
                    source: "lmstudio".to_string(),
                    mmproj_path: None,
                });
                Ok(())
            })
            .unwrap();
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        assert!(h.starters.register(spec, &dir).await.is_err());
        let cfg = h.node_config.snapshot();
        assert_eq!(cfg.approved_model_sources.len(), 1);
        assert_eq!(cfg.approved_model_sources[0].source, "lmstudio");
        assert!(h.registry.local_models_async().await.is_empty());
    }

    #[tokio::test]
    async fn cancel_and_concurrency_gates_never_touch_the_network() {
        let h = harness(true);
        let spec = starter_spec("gemma-3-4b-it").unwrap();
        // Insufficient disk is refused before any state or network effect.
        let tiny_disk = DeviceCapacity {
            free_disk_bytes: 1024,
            ..DeviceCapacity::default()
        };
        assert!(h
            .starters
            .start_download(spec.id, tiny_disk, false)
            .await
            .is_err());
        assert!(h.starters.download.lock().unwrap().is_none());

        // Simulate an in-flight download.
        let flag = Arc::new(AtomicBool::new(false));
        *h.starters.download.lock().unwrap() = Some(StarterDownloadState {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            state: "downloading",
            phase: "downloading",
            downloaded_bytes: 0,
            total_bytes: spec.total_bytes(),
            file_index: 1,
            file_count: 2,
            current_file: spec.model.filename.to_string(),
            error: None,
        });
        *h.starters.cancel.lock().unwrap() = Some(flag.clone());

        let err = h
            .starters
            .start_download("gemma-4-12b-it", DeviceCapacity::default(), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already in progress"));
        assert!(h.starters.remove(spec.id).await.is_err(), "cancel first");

        let status = h.starters.status(DeviceCapacity::default()).await;
        assert_eq!(status["download"]["state"], "downloading");
        assert_eq!(status["models"].as_array().unwrap().len(), 4);
        assert_eq!(status["recommended_id"], "gemma-3-4b-it");
        assert_eq!(status["restart_required"], false);

        h.starters
            .apply(StarterAction::Cancel {}, false, DeviceCapacity::default())
            .await
            .unwrap();
        assert!(flag.load(Ordering::SeqCst), "cancel flag raised");
        assert_eq!(
            h.starters.download.lock().unwrap().as_ref().unwrap().phase,
            "cancelling"
        );
        assert!(h.starters.cancel.lock().unwrap().is_none());
        // Later progress from the worker task never un-cancels the UI.
        h.starters.update_download(|state| {
            state.phase = "downloading";
            state.downloaded_bytes = 42;
        });
        let state = h.starters.download.lock().unwrap().clone().unwrap();
        assert_eq!(state.phase, "cancelling");
        assert_eq!(state.downloaded_bytes, 42);

        // A failed download's error state is cleared by Cancel.
        if let Some(state) = h.starters.download.lock().unwrap().as_mut() {
            state.state = "error";
        }
        h.starters.cancel();
        assert!(h.starters.download.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn status_reports_restart_needed_for_installed_models_on_consume_only_nodes() {
        let h = harness(false);
        let spec = starter_spec("gemma-3-4b-it").unwrap();
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        fs::create_dir_all(&dir).unwrap();
        // Sparse files with the pinned sizes stand in for verified downloads.
        for file in spec.files() {
            fs::File::create(dir.join(file.filename))
                .unwrap()
                .set_len(file.size_bytes)
                .unwrap();
        }
        let status = h.starters.status(DeviceCapacity::default()).await;
        let entry = &status["models"][0];
        assert_eq!(entry["id"], spec.id);
        assert_eq!(entry["installed"], true);
        assert_eq!(entry["registered"], false);
        assert_eq!(entry["setup"], "needs_register", "verified but not saved");
        assert_eq!(status["restart_required"], false, "not yet persisted");
        assert_eq!(status["models"][1]["setup"], "download");
        h.node_config
            .update(|cfg| {
                cfg.approved_model_sources.push(ApprovedModelSource {
                    name: spec.id.to_string(),
                    path: dir.join(spec.model.filename),
                    source: STARTER_SOURCE.to_string(),
                    mmproj_path: None,
                });
                Ok(())
            })
            .unwrap();
        let status = h.starters.status(DeviceCapacity::default()).await;
        assert_eq!(status["models"][0]["setup"], "restart");
        assert_eq!(
            status["models"][1]["setup"], "download",
            "per model, not global"
        );
        assert_eq!(status["restart_required"], true);
        assert_eq!(status["local_worker_active"], false);
    }

    #[test]
    fn setup_state_names_the_next_step_per_model() {
        assert_eq!(setup_state(false, false, false, true), "download");
        assert_eq!(setup_state(true, false, false, true), "needs_register");
        assert_eq!(setup_state(true, true, false, false), "restart");
        // A live worker is still verifying it during startup hydration.
        assert_eq!(setup_state(true, true, false, true), "loading");
        assert_eq!(setup_state(true, true, true, true), "ready");
        // Loaded is what matters to Chat, even if files went missing since.
        assert_eq!(setup_state(false, false, true, false), "ready");
    }

    #[tokio::test]
    async fn registration_never_renames_or_shadows_registry_content() {
        // The same weights already loaded under the user's own name.
        let h = harness(true);
        let spec = installed_fake(&h, "fake-renamed");
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        let cid = spec.model_cid().unwrap();
        h.registry
            .import_verified_gguf_file(
                h.starters.ctx.artifact_store.clone(),
                dir.clone(),
                dir.join(spec.model.filename),
                None,
                h.verified.clone(),
                "my-own-copy",
                STARTER_CONTEXT_LENGTH,
                1,
                "llama.cpp",
            )
            .await
            .unwrap();
        let err = h.starters.register(spec, &dir).await.unwrap_err();
        assert!(err.to_string().contains("my-own-copy"), "{err}");
        let loaded = h.registry.local_models_async().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].model_id, "my-own-copy", "user's name kept");
        assert_eq!(loaded[0].model_cid, cid);
        assert!(h.node_config.snapshot().approved_model_sources.is_empty());
        assert!(
            h.starters
                .start_download(spec.id, DeviceCapacity::default(), false)
                .await
                .is_err(),
            "refused before any download starts"
        );
        assert!(h.starters.download.lock().unwrap().is_none());

        // A different model already holds the starter's alias.
        let h = harness(true);
        let spec = installed_fake(&h, "fake-alias");
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        let other_dir = h.artifacts.join("other");
        fs::create_dir_all(&other_dir).unwrap();
        let mut other = gguf_bytes(4096);
        other[40] = 0x22;
        fs::write(other_dir.join("other.gguf"), &other).unwrap();
        h.registry
            .import_verified_gguf_file(
                h.starters.ctx.artifact_store.clone(),
                other_dir.clone(),
                other_dir.join("other.gguf"),
                None,
                h.verified.clone(),
                spec.id,
                STARTER_CONTEXT_LENGTH,
                1,
                "llama.cpp",
            )
            .await
            .unwrap();
        let err = h.starters.register(spec, &dir).await.unwrap_err();
        assert!(err.to_string().contains("different model"), "{err}");
        assert!(h.node_config.snapshot().approved_model_sources.is_empty());
    }

    #[test]
    fn installed_content_holding_the_alias_blocks_registration() {
        let spec = starter_spec("gemma-3-4b-it").unwrap();
        let cid = spec.model_cid().unwrap();
        let installed = |model_cid| InstalledModel {
            model_id: spec.id.to_string(),
            model_cid,
            format: "gguf".to_string(),
            size_bytes: spec.model.size_bytes,
            installed_at: 0,
        };
        // Pulled from a circle peer under the same name but different bytes:
        // registering would make the whole installed catalog fail to restore.
        assert!(registration_conflict(spec, cid, &[], &[installed(ModelCid([9; 32]))]).is_some());
        // The starter's own earlier install is not a conflict.
        assert!(registration_conflict(spec, cid, &[], &[installed(cid)]).is_none());
        assert!(registration_conflict(spec, cid, &[], &[]).is_none());
    }

    #[tokio::test]
    async fn failed_hot_import_rolls_back_the_saved_registration() {
        let h = harness(true);
        let spec = installed_fake(&h, "fake-rollback");
        let dir = h.artifacts.join(STARTER_DIR_NAME).join(spec.id);
        // A file where the worker-visible model directory belongs makes the
        // import fail after the settings were saved.
        fs::create_dir_all(&h.artifacts).unwrap();
        fs::write(&h.verified, b"not a directory").unwrap();

        assert!(h.starters.register(spec, &dir).await.is_err());
        let cfg = h.node_config.snapshot();
        assert!(
            cfg.approved_model_sources.is_empty(),
            "fresh install undone"
        );
        assert!(!cfg.approved_local_models.iter().any(|m| m == spec.id));

        // A re-registration restores the earlier saved entry exactly.
        let earlier = ApprovedModelSource {
            name: spec.id.to_string(),
            path: h.artifacts.join("earlier").join("fake-Q4_K_M.gguf"),
            source: STARTER_SOURCE.to_string(),
            mmproj_path: None,
        };
        h.node_config
            .update(|cfg| {
                cfg.approved_model_sources.push(earlier.clone());
                cfg.approved_local_models.push(spec.id.to_string());
                Ok(())
            })
            .unwrap();
        assert!(h.starters.register(spec, &dir).await.is_err());
        let cfg = h.node_config.snapshot();
        assert_eq!(cfg.approved_model_sources, vec![earlier]);
        assert!(cfg.approved_local_models.iter().any(|m| m == spec.id));
        assert!(h.registry.local_models_async().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn waits_end_on_cancel_or_stall_without_any_network() {
        let flag = AtomicBool::new(false);
        let ready = cancellable(async { 7 }, &flag, STALL_TIMEOUT, "stalled")
            .await
            .unwrap();
        assert_eq!(ready, 7);

        // A server that never answers (no header, no bytes) times out.
        let err = cancellable(
            std::future::pending::<()>(),
            &flag,
            STALL_TIMEOUT,
            "no reply",
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "no reply");

        // Cancel is noticed within one poll even while nothing arrives.
        let flag = Arc::new(AtomicBool::new(false));
        let raise = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            raise.store(true, Ordering::SeqCst);
        });
        let started = tokio::time::Instant::now();
        let err = cancellable(
            std::future::pending::<()>(),
            &flag,
            STALL_TIMEOUT,
            "no reply",
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), CANCELLED);
        assert!(started.elapsed() < Duration::from_secs(3) + CANCEL_POLL * 2);
    }

    #[cfg(unix)]
    #[test]
    fn verified_weights_are_shared_with_the_content_store_without_copying() {
        use std::os::unix::fs::MetadataExt;
        let artifacts = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(artifacts.path().to_path_buf()).unwrap();
        let bytes = gguf_bytes(8192);
        let spec = file_spec_for(&bytes, "model.gguf");
        let dir = artifacts.path().join(STARTER_DIR_NAME).join("m");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("model.gguf");
        fs::write(&source, &bytes).unwrap();

        preseed_verified_blob(&store, &source, &spec).unwrap();
        let blob_id = phase_artifact_server::BlobId::from_hex(spec.sha256).unwrap();
        let blob = store.get_blob_path(&blob_id).expect("blob published");
        assert_eq!(
            fs::metadata(&blob).unwrap().ino(),
            fs::metadata(&source).unwrap().ino(),
            "store shares the verified inode"
        );
        // Idempotent once published; source untouched.
        preseed_verified_blob(&store, &source, &spec).unwrap();
        assert!(source.exists());

        // After Remove, the verified store copy is relinked instead of re-downloaded.
        fs::remove_file(&source).unwrap();
        relink_verified_blob(&store, &dir, &spec).unwrap();
        assert!(verify_starter_file(&source, &spec).is_ok());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        // A mismatched source is never published under the pinned CID.
        let other = tempfile::tempdir().unwrap();
        let other_store = ArtifactStore::new(other.path().to_path_buf()).unwrap();
        let wrong = other.path().join("wrong.gguf");
        fs::write(&wrong, gguf_bytes(8191)).unwrap();
        assert!(preseed_verified_blob(&other_store, &wrong, &spec).is_err());
        assert!(other_store.get_blob_path(&blob_id).is_none());
        assert!(wrong.exists(), "failed commit never removes the source");
        assert!(relink_verified_blob(&other_store, other.path(), &spec).is_err());
    }
}
