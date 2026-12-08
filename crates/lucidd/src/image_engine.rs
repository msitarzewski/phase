// SPDX-License-Identifier: AGPL-3.0-or-later
//! Image orchestration is owned by lucidd, not by any frontend. Reuses the
//! Phase Worker/manifest/receipt contract and the same execution-slot queue.
mod cluster;
use crate::{
    node_config::{ensure_private_dir, NodeConfigStore},
    ollama::{ModelActivationOp, ModelActivator},
    policy::{PolicyDecision, PolicyEngine},
    router::queue::{QueueCaller, SlotQueue},
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
pub use cluster::ClusterContext;
use cluster::{HelperConfig, ImageCluster};
use futures_util::StreamExt;
use lumend::worker::{self, ComponentPaths, ImageArtifact, ImageWorker, Runtime, RuntimePlacement};
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_protocol::{
    CommitmentAccumulator, Completion, ImageGenComponents, ImageGenJobSpec, ImageGenPlacement,
    ImageGenProfile, JobEvent, JobSpec, Worker,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{mpsc, Mutex};

const MAX_IMAGE: usize = 16 * 1024 * 1024;
const MAX_CONFIG: usize = 128 * 1024;
const MAX_MODELS: usize = 32;
const MAX_MODEL_HEADER: u64 = 8 * 1024 * 1024;
const MAX_SELECTION: usize = 32 * 1024;
const RUNTIME_PROVISIONING_ERROR: &str = "Arbitrary executable paths are not accepted; only the managed pinned image runtime or owner-private developer configuration is supported";
pub const MAX_IMAGE_REQUEST: usize = MAX_IMAGE.div_ceil(3) * 4 + 8192;

fn reference_payload(reference: &str) -> Result<&str> {
    let encoded = reference
        .strip_prefix("data:image/png;base64,")
        .context("Reference must be PNG")?;
    ensure!(
        !encoded.is_empty() && encoded.len() <= MAX_IMAGE.div_ceil(3) * 4,
        "Invalid reference PNG size"
    );
    Ok(encoded)
}

#[derive(Clone, Deserialize, Serialize)]
struct PinnedFile {
    path: PathBuf,
    sha256: String,
}
impl PinnedFile {
    fn import_model(path: PathBuf) -> Result<Self> {
        ensure!(
            path.is_absolute()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("safetensors")),
            "Choose a SafeTensors model file"
        );
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_file(),
            "Choose a regular model file (not a symlink)"
        );
        let mut file = fs::File::open(&path)?;
        let opened = file.metadata()?;
        ensure!(
            same_file(&metadata, &opened),
            "Model file changed during selection"
        );
        validate_model_header(&mut file, opened.len())?;
        // Hash the same descriptor whose tensor metadata was checked, not a
        // reopened arbitrary path. Only the native selection can reach here.
        file.rewind()?;
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        let mut remaining = opened.len();
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let count = file.read(&mut buffer[..remaining.min(64 * 1024) as usize])?;
            ensure!(count > 0, "Model file changed while hashing");
            hasher.update(&buffer[..count]);
            remaining -= count as u64;
        }
        ensure!(
            same_file(&opened, &file.metadata()?)
                && same_file(&opened, &fs::symlink_metadata(&path)?),
            "Model file changed while hashing"
        );
        Ok(Self {
            path: path.canonicalize()?,
            sha256: hex::encode(hasher.finish().as_ref()),
        })
    }
}

fn same_file(expected: &fs::Metadata, actual: &fs::Metadata) -> bool {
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

fn validate_model_header(file: &mut impl Read, size: u64) -> Result<()> {
    let mut length = [0u8; 8];
    file.read_exact(&mut length)
        .context("Invalid model header")?;
    let length = u64::from_le_bytes(length);
    ensure!(
        (2..=MAX_MODEL_HEADER).contains(&length) && length <= size.saturating_sub(8),
        "Invalid model header size"
    );
    let mut header = vec![0; length as usize];
    file.read_exact(&mut header)?;
    let tensors: serde_json::Map<String, Value> =
        serde_json::from_slice(&header).context("Invalid SafeTensors metadata")?;
    ensure!(tensors.len() <= 8192, "Too many model tensors");
    let data_size = size - 8 - length;
    let mut ranges = Vec::new();
    for (name, tensor) in tensors {
        if name == "__metadata__" {
            ensure!(
                tensor
                    .as_object()
                    .is_some_and(|map| map.values().all(Value::is_string)),
                "Invalid model metadata"
            );
            continue;
        }
        let element_size = match tensor["dtype"].as_str() {
            Some("BOOL" | "U8" | "I8" | "F8_E4M3" | "F8_E5M2") => 1u64,
            Some("U16" | "I16" | "F16" | "BF16") => 2,
            Some("U32" | "I32" | "F32") => 4,
            Some("U64" | "I64" | "F64") => 8,
            _ => bail!("Unsupported model tensor type"),
        };
        let shape = tensor["shape"].as_array().context("Invalid tensor shape")?;
        ensure!(shape.len() <= 64, "Invalid tensor rank");
        let bytes = shape
            .iter()
            .try_fold(element_size, |bytes, dimension| {
                bytes.checked_mul(dimension.as_u64()?)
            })
            .context("Invalid tensor size")?;
        let offsets = tensor["data_offsets"]
            .as_array()
            .context("Invalid tensor offsets")?;
        ensure!(offsets.len() == 2, "Invalid tensor offsets");
        let start = offsets[0].as_u64().context("Invalid tensor start")?;
        let end = offsets[1].as_u64().context("Invalid tensor end")?;
        ensure!(
            start.checked_add(bytes) == Some(end) && end <= data_size,
            "Tensor outside model payload"
        );
        if start != end {
            ranges.push((start, end));
        }
    }
    ranges.sort_unstable();
    ensure!(
        ranges.first().is_some_and(|r| r.0 == 0)
            && ranges.last().is_some_and(|r| r.1 == data_size)
            && ranges.windows(2).all(|pair| pair[0].1 == pair[1].0),
        "Incomplete or overlapping model tensor data"
    );
    Ok(())
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Profile {
    Sd15,
    Flux3Klein,
    #[serde(rename = "qwen-image-2.1-turbo")]
    QwenTurbo,
}
impl Profile {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sd15 => "sd15",
            Self::Flux3Klein => "flux3-klein",
            Self::QwenTurbo => "qwen-image-2.1-turbo",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Model {
    alias: String,
    profile: Profile,
    weights: PinnedFile,
    text_encoder: Option<PinnedFile>,
    vae: Option<PinnedFile>,
}
fn default_image_budget() -> u32 {
    8
}
#[derive(Deserialize, Serialize)]
struct Config {
    runtime: Option<PinnedFile>,
    #[serde(default)]
    managed_runtime: bool,
    models: Vec<Model>,
    #[serde(default = "default_image_budget")]
    max_vram_gib: u32,
    #[serde(default)]
    helper: Option<HelperConfig>,
    #[serde(default)]
    share_images: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            runtime: None,
            managed_runtime: false,
            models: Vec::new(),
            max_vram_gib: default_image_budget(),
            helper: None,
            share_images: false,
        }
    }
}
fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 80
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn read_private_file(state: &Path, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let parent = fs::symlink_metadata(state)?;
    ensure!(
        parent.is_dir() && meta.is_file() && meta.len() <= limit as u64,
        "Invalid private LUMEN file"
    );
    #[cfg(unix)]
    let private = |metadata: &fs::Metadata| {
        use std::os::unix::fs::MetadataExt;
        parent.mode() & 0o077 == 0
            && metadata.mode() & 0o077 == 0
            && metadata.uid() == parent.uid()
            && metadata.nlink() == 1
    };
    #[cfg(not(unix))]
    let private = |_: &fs::Metadata| true;
    ensure!(
        private(&meta),
        "LUMEN files must be owner-private, single-link regular files"
    );
    let file = fs::File::open(path)?;
    let opened = file.metadata()?;
    ensure!(
        same_file(&meta, &opened) && private(&opened),
        "Private LUMEN file changed while opening"
    );
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    let after = fs::symlink_metadata(path)?;
    ensure!(
        bytes.len() <= limit && same_file(&opened, &after) && private(&after),
        "Invalid private LUMEN file"
    );
    Ok(Some(bytes))
}

fn read_config(state: &Path) -> Result<Config> {
    match read_private_file(state, &state.join("lumen-config.json"), MAX_CONFIG)? {
        Some(bytes) => {
            let config: Config = serde_json::from_slice(&bytes)?;
            ensure!(
                config.models.len() <= MAX_MODELS && (1..=256).contains(&config.max_vram_gib),
                "Invalid image catalog or budget"
            );
            Ok(config)
        }
        None => Ok(Config::default()),
    }
}
fn save_config(state: &Path, config: &Config) -> Result<()> {
    crate::consumer::atomic_private_write(
        &state.join("lumen-config.json"),
        &serde_json::to_vec(config)?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "action", rename_all = "snake_case")]
pub enum ConfigUpdate {
    Runtime {
        runtime: PathBuf,
    },
    InstallManagedRuntime {
        #[serde(default)]
        confirm_permission: bool,
    },
    Budget {
        max_vram_gib: u32,
    },
    Import {
        #[serde(deserialize_with = "deserialize_selection_id")]
        selection_id: uuid::Uuid,
    },
    Remove {
        alias: String,
    },
    Helper {
        runtime: PathBuf,
        device: String,
    },
    Share {
        enabled: bool,
    },
}

impl ConfigUpdate {
    fn check_provisioning(&self) -> Result<()> {
        ensure!(
            !matches!(self, Self::Runtime { .. } | Self::Helper { .. }),
            RUNTIME_PROVISIONING_ERROR
        );
        if let Self::InstallManagedRuntime { confirm_permission } = self {
            ensure!(
                *confirm_permission,
                "Explicit user permission is required to install the image runtime"
            );
        }
        Ok(())
    }
}

fn deserialize_selection_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<uuid::Uuid, D::Error> {
    let value = String::deserialize(deserializer)?;
    uuid::Uuid::parse_str(&value).map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSelection {
    alias: String,
    profile: String,
    weights: PathBuf,
    text_encoder: Option<PathBuf>,
    vae: Option<PathBuf>,
}

fn take_model_selection(state: &Path, selection_id: uuid::Uuid) -> Result<ModelSelection> {
    let path = state.join(format!("lumen-selection-{}.json", selection_id.simple()));
    let bytes = read_private_file(state, &path, MAX_SELECTION)?
        .context("Native model selection required")?;
    let age = fs::symlink_metadata(&path)?
        .modified()?
        .elapsed()
        .context("Invalid selection time")?;
    // Consume before importing any path; even failed imports cannot be replayed.
    fs::remove_file(&path)?;
    ensure!(
        age <= std::time::Duration::from_secs(300),
        "Native model selection expired"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImageRoute {
    #[default]
    Auto,
    Local,
    Distributed,
}
fn resolve_image_route(route: ImageRoute, managed: bool, cluster_enabled: bool) -> Result<bool> {
    if route == ImageRoute::Distributed {
        ensure!(
            !managed,
            "Managed image runtime supports local generation only; select Local"
        );
        ensure!(
            cluster_enabled,
            "Enable Trusted Circle cluster mode before distributed image generation"
        );
        return Ok(true);
    }
    Ok(route == ImageRoute::Auto && cluster_enabled && !managed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateRequest {
    pub request_id: String,
    pub model: String,
    pub prompt: String,
    pub width: u32,
    pub height: u32,
    pub seed: u32,
    #[serde(default)]
    pub reference_data_url: Option<String>,
    #[serde(default)]
    pub execution: ImageRoute,
}

impl GenerateRequest {
    fn validate(&self) -> Result<()> {
        ensure!(
            uuid::Uuid::parse_str(&self.request_id).is_ok() && valid_alias(&self.model),
            "Invalid request or image model"
        );
        ensure!(
            !self.prompt.trim().is_empty()
                && self.prompt.len() <= 4096
                && !self.prompt.contains('\0'),
            "Prompt must be 1–4096 UTF-8 bytes"
        );
        ensure!(
            [self.width, self.height]
                .iter()
                .all(|n| (64..=1024).contains(n) && n % 64 == 0),
            "Dimensions must be multiples of 64 in 64..=1024"
        );
        if let Some(reference) = &self.reference_data_url {
            reference_payload(reference)?;
        }
        Ok(())
    }
}

/// Metadata-only image activity. No model alias, paths, caller IDs,
/// outputs, prompts or CIDs are exposed through the monitor.
#[derive(Clone, Serialize)]
struct ImageActivity {
    role: &'static str,
    route: &'static str,
    phase: &'static str,
    fraction: Option<f32>,
    block_counts: Vec<u32>,
}
struct ActivityGuard(Arc<ImageEngine>);
impl Drop for ActivityGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.activity.lock() {
            *slot = None;
        }
    }
}
fn lumen_scratch_dir(state: &Path, identity: &NodeIdentity) -> PathBuf {
    let key_hex = hex::encode(identity.verifying_key().to_bytes());
    state.join(format!("lumen-jobs-{}", &key_hex[..16]))
}

fn sweep_orphaned_lumen_job_dirs(scratch_dir: &Path) {
    let Ok(root_meta) = fs::symlink_metadata(scratch_dir) else {
        return;
    };
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return;
    }
    let Ok(entries) = fs::read_dir(scratch_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("lumen-job-") && !name_str.starts_with("lumen-helper-") {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

pub struct ImageEngine {
    state: PathBuf,
    identity: NodeIdentity,
    queue: Arc<SlotQueue>,
    policy: Arc<PolicyEngine>,
    node_config: Arc<NodeConfigStore>,
    text_activator: Option<ModelActivator>,
    config_lock: Mutex<()>,
    cluster: ImageCluster,
    activity: std::sync::Mutex<Option<ImageActivity>>,
}

impl ImageEngine {
    pub fn new(
        state: PathBuf,
        identity: NodeIdentity,
        queue: Arc<SlotQueue>,
        policy: Arc<PolicyEngine>,
        node_config: Arc<NodeConfigStore>,
        text_activator: Option<ModelActivator>,
        cluster: ClusterContext,
    ) -> Self {
        let scratch = lumen_scratch_dir(&state, &identity);
        sweep_orphaned_lumen_job_dirs(&scratch);
        Self {
            state,
            identity,
            queue,
            policy,
            node_config,
            text_activator,
            config_lock: Mutex::new(()),
            cluster: ImageCluster::new(cluster),
            activity: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn scratch_dir(&self) -> PathBuf {
        lumen_scratch_dir(&self.state, &self.identity)
    }

    pub fn install_cluster_handlers(
        self: &Arc<Self>,
        text: Option<phase_net::CapacityOfferHandler>,
    ) -> Result<()> {
        self.cluster.install(self.clone(), text)
    }

    pub fn activity(&self) -> Value {
        self.activity
            .lock()
            .ok()
            .and_then(|activity| activity.as_ref().and_then(|a| serde_json::to_value(a).ok()))
            .unwrap_or(Value::Null)
    }
    fn activity_guard(self: &Arc<Self>, role: &'static str, route: &'static str) -> ActivityGuard {
        if let Ok(mut slot) = self.activity.lock() {
            *slot = Some(ImageActivity {
                role,
                route,
                phase: "preparing",
                fraction: None,
                block_counts: Vec::new(),
            });
        }
        ActivityGuard(self.clone())
    }
    fn update_activity(&self, phase: &'static str, fraction: Option<f32>, counts: Option<&[u32]>) {
        if let Ok(mut slot) = self.activity.lock() {
            if let Some(activity) = slot.as_mut() {
                activity.phase = phase;
                activity.fraction = fraction;
                if let Some(counts) = counts {
                    activity.block_counts = counts.to_vec();
                }
            }
        }
    }

    pub fn status(&self) -> Result<Value> {
        Ok(self.status_with(&read_config(&self.state)?))
    }
    fn status_with(&self, config: &Config) -> Value {
        let availability = crate::runtime_manager::managed_sd_cli_available();
        let available = availability.is_ok();
        json!({
            "configured": config.runtime.is_some() && (!config.managed_runtime || available),
            "managed_runtime": config.managed_runtime,
            "managed_runtime_available": available,
            "managed_runtime_unavailable_reason": availability.err().map(|err| err.to_string()),
            "max_vram_gib": config.max_vram_gib,
            "cluster_enabled": self.node_config.snapshot().cluster_enabled,
            // Managed upstream archives cannot execute distributed placement.
            // Developer-runtime offers are obtained at job admission.
            "distributed_ready": if config.managed_runtime { json!(false) } else { Value::Null },
            "distributed_profiles": if config.managed_runtime { Vec::<&str>::new() } else { vec!["qwen-image-2.1-turbo"] },
            "helper_configured":config.helper.is_some(),
            "share_images":config.share_images,
            "models": config.models.iter().map(|m| json!({"alias":m.alias, "profile":m.profile.as_str()})).collect::<Vec<_>>()
        })
    }

    pub async fn update(&self, update: ConfigUpdate, tor_active: bool) -> Result<Value> {
        // Refuse executable paths before touching configuration or disk, even
        // for an authenticated control-token caller.
        ensure!(!tor_active, "Image execution is disabled in Tor mode");
        update.check_provisioning()?;
        let _guard = self.config_lock.lock().await;
        if matches!(update, ConfigUpdate::InstallManagedRuntime { .. }) {
            crate::runtime_manager::managed_sd_cli_available()?;
            let _permit = self
                .queue
                .try_acquire_exclusive(QueueCaller::Local)
                .context("GPU is busy with another workload")?;
            let mut config = read_config(&self.state)?;
            if config.managed_runtime {
                if let Some(pin) = &config.runtime {
                    let state = self.state.clone();
                    let pin = pin.clone();
                    if tokio::task::spawn_blocking(move || {
                        crate::runtime_manager::verify_managed_sd_cli(
                            &state,
                            &pin.path,
                            &pin.sha256,
                        )
                    })
                    .await?
                    .is_ok()
                    {
                        return Ok(self.status_with(&config));
                    }
                }
            }
            let (stage, path, sha256) =
                crate::runtime_manager::stage_managed_sd_cli(&self.state, tor_active)
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("Managed image runtime installation or verification failed")
                    })?;
            config.runtime = Some(PinnedFile {
                path: path.clone(),
                sha256,
            });
            config.managed_runtime = true;
            // Publish the new private config pointer only after full verification.
            // Keep the previous distribution intact; no active job is replaced.
            if save_config(&self.state, &config).is_err() {
                // The atomic writer may report a directory sync error after rename.
                // Never delete a runtime already referenced by durable configuration.
                if read_config(&self.state).is_ok_and(|c| c.runtime.is_some_and(|p| p.path == path))
                {
                    let _ = stage.keep();
                }
                bail!("Managed image runtime configuration could not be activated");
            }
            // The pointer writer syncs its own parent after rename. Keep
            // the published generation even if the final directory sync fails.
            let committed_stage = stage.keep();
            crate::runtime_manager::sync_managed_sd_cli_directories(&committed_stage).map_err(
                |_| anyhow::anyhow!("Managed image runtime publication could not be synchronized"),
            )?;
            return Ok(self.status_with(&config));
        }
        let state = self.state.clone();
        let config = tokio::task::spawn_blocking(move || {
            let mut config = read_config(&state)?;
            match update {
                ConfigUpdate::Runtime { .. }
                | ConfigUpdate::Helper { .. }
                | ConfigUpdate::InstallManagedRuntime { .. } => {
                    bail!(RUNTIME_PROVISIONING_ERROR)
                }
                ConfigUpdate::Budget { max_vram_gib } => {
                    ensure!(
                        (1..=256).contains(&max_vram_gib),
                        "Image VRAM budget must be 1–256 GiB"
                    );
                    config.max_vram_gib = max_vram_gib;
                }
                ConfigUpdate::Share { enabled } => {
                    ensure!(
                        !enabled || config.helper.is_some(),
                        "Manually provision a trusted pinned helper runtime first"
                    );
                    config.share_images = enabled;
                }
                ConfigUpdate::Remove { alias } => config.models.retain(|m| m.alias != alias),
                ConfigUpdate::Import { selection_id } => {
                    let ModelSelection {
                        alias,
                        profile,
                        weights,
                        text_encoder,
                        vae,
                    } = take_model_selection(&state, selection_id)?;
                    ensure!(valid_alias(&alias), "Invalid image model alias");
                    let profile = match profile.as_str() {
                        "sd15" => Profile::Sd15,
                        "flux3-klein" => Profile::Flux3Klein,
                        "qwen-image-2.1-turbo" => Profile::QwenTurbo,
                        _ => bail!("Unknown image profile"),
                    };
                    ensure!(
                        if profile == Profile::Sd15 {
                            text_encoder.is_none() && vae.is_none()
                        } else {
                            text_encoder.is_some() && vae.is_some()
                        },
                        "Incorrect model components"
                    );
                    ensure!(
                        config.models.len() < MAX_MODELS
                            || config.models.iter().any(|m| m.alias == alias),
                        "Image catalog is full"
                    );
                    let model = Model {
                        alias,
                        profile,
                        weights: PinnedFile::import_model(weights)?,
                        text_encoder: text_encoder.map(PinnedFile::import_model).transpose()?,
                        vae: vae.map(PinnedFile::import_model).transpose()?,
                    };
                    config.models.retain(|m| m.alias != model.alias);
                    config.models.push(model);
                    config.models.sort_by(|a, b| a.alias.cmp(&b.alias));
                }
            }
            ensure_private_dir(&state)?;
            save_config(&state, &config)?;
            Ok::<_, anyhow::Error>(config)
        })
        .await??;
        Ok(self.status_with(&config))
    }

    /// Acquire shared GPU exclusivity before starting a background worker.
    /// Dropping the HTTP body cancels the job and the permit remains held
    /// until the stopped worker has actually returned its terminal receipt.
    pub fn start(self: &Arc<Self>, request: GenerateRequest) -> Result<mpsc::Receiver<Value>> {
        request.validate()?;
        ensure!(
            matches!(
                self.policy.should_serve_self(&request.model),
                PolicyDecision::Allow
            ),
            "Node is paused"
        );
        let _config_guard = self
            .config_lock
            .try_lock()
            .context("Image configuration is being updated")?;
        let config = read_config(&self.state)?;
        if config.managed_runtime {
            crate::runtime_manager::managed_sd_cli_available()?;
        }
        let distributed = resolve_image_route(
            request.execution,
            config.managed_runtime,
            self.node_config.snapshot().cluster_enabled,
        )?;
        ensure!(
            config.runtime.is_some(),
            "Configure a trusted image runtime first"
        );
        let model = config
            .models
            .iter()
            .find(|m| m.alias == request.model)
            .context("Image model not imported")?;
        ensure!(!distributed || model.profile==Profile::QwenTurbo, "Distributed placement currently requires Qwen Image 2.1 Turbo; select Local explicitly for other profiles");
        ensure!(
            request.reference_data_url.is_none() || model.profile == Profile::Flux3Klein,
            "Reference editing requires FLUX.3 Klein"
        );
        let gpu = self
            .cluster
            .gate()
            .try_image()
            .context("GPU is in use by text RPC")?;
        let permit = self
            .queue
            .try_acquire_exclusive(QueueCaller::Local)
            .context("GPU is busy with another workload")?;
        let (tx, rx) = mpsc::channel(16);
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let (_permit, _gpu) = (permit, gpu);
            let _activity = engine.activity_guard(
                "coordinator",
                if distributed { "distributed" } else { "local" },
            );
            if let Err(error) = engine.run(request, config, distributed, &tx).await {
                // No prompts, paths, raw native diagnostics or peer IDs enter
                // logs or client-facing errors.
                let _ = error;
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(json!({"type":"error","message":"Image generation failed or was cancelled"}))).await;
            }
        });
        Ok(rx)
    }

    async fn run(
        &self,
        request: GenerateRequest,
        config: Config,
        distributed: bool,
        tx: &mpsc::Sender<Value>,
    ) -> Result<()> {
        let _ = tx
            .try_send(json!({"type":"progress","fraction":null,"message":"Preparing image model"}));
        ensure!(!tx.is_closed(), "Image client cancelled");
        ensure_private_dir(&self.state)?;
        let scratch = self.scratch_dir();
        ensure_private_dir(&scratch)?;
        let dir = worker::private_tempdir_in(&scratch, "lumen-job-")?;
        let runtime = config.runtime.context("Missing runtime")?;
        // Defer the distribution check until the worker's actual spawn
        // boundary rather than leaving a gap during model preparation.
        let pre_spawn_verify: Option<worker::RuntimePreflight> = if config.managed_runtime {
            let state = self.state.clone();
            Some(Arc::new(move |runtime: &Runtime| {
                crate::runtime_manager::verify_managed_sd_cli(
                    &state,
                    &runtime.executable,
                    &runtime.sha256,
                )
            }))
        } else {
            None
        };
        let model = config
            .models
            .into_iter()
            .find(|m| m.alias == request.model)
            .context("Missing model")?;
        // Reject invalid references before unloading a resident text model or
        // arranging peer capacity. Only verified bytes enter the image job.
        let (reference_image, reference_image_cid) = match request.reference_data_url.as_deref() {
            None => (None, None),
            Some(reference) => {
                let bytes = STANDARD.decode(reference_payload(reference)?)?;
                ensure!(bytes.len() <= MAX_IMAGE, "Reference too large");
                let cid = BlobId::from_content(&bytes).to_string();
                let path = dir.path().join("reference.png");
                crate::consumer::atomic_private_write(&path, &bytes)?;
                worker::read_reference_png(&path, &cid)?;
                (Some(path), Some(cid))
            }
        };
        ensure!(!tx.is_closed(), "Image client cancelled");
        if let Some(activate) = &self.text_activator {
            activate(ModelActivationOp::UnloadForImage).await?;
        }
        ensure!(!tx.is_closed(), "Image client cancelled");
        let plan = if distributed {
            self.update_activity("planning", None, None);
            let _=tx.try_send(json!({"type":"progress","fraction":null,"message":"Checking trusted-circle image slice capacity"}));
            let planned = tokio::select! {
                biased;
                _ = tx.closed() => bail!("Image client cancelled"),
                result = self.cluster.plan(
                    self,
                    config.max_vram_gib,
                    &model,
                    request.width,
                    request.height,
                ) => result,
            };
            match planned {
                Ok(plan) => Some(plan),
                Err(_) => {
                    tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(json!({"type":"error","message":"Distributed image placement unavailable: check compatible authorized helpers and combined GPU capacity"}))).await??;
                    return Ok(());
                }
            }
        } else {
            None
        };
        ensure!(!tx.is_closed(), "Image client cancelled");
        self.update_activity("loading", None, plan.as_ref().map(|p| p.counts.as_slice()));
        let placement = plan.as_ref().map(|plan| ImageGenPlacement {
            plan_sha256: plan.fingerprint.clone(),
            block_counts: plan.counts.clone(),
        });
        let (components, paths, steps, sampler, scheduler) = match model.profile {
            Profile::Sd15 => (None, None, 20, "euler_a", "discrete"),
            Profile::Flux3Klein | Profile::QwenTurbo => {
                let (profile, steps) = if model.profile == Profile::Flux3Klein {
                    (ImageGenProfile::Flux3Klein, 16)
                } else {
                    (ImageGenProfile::QwenImage21Turbo, 8)
                };
                let te = model.text_encoder.context("Missing text encoder")?;
                let vae = model.vae.context("Missing VAE")?;
                (
                    Some(ImageGenComponents {
                        text_encoder_cid: te.sha256,
                        vae_cid: vae.sha256,
                        profile,
                    }),
                    Some(ComponentPaths {
                        text_encoder: te.path,
                        vae: vae.path,
                    }),
                    steps,
                    "euler",
                    "model_default",
                )
            }
        };
        let spec = ImageGenJobSpec {
            model_cid: model.weights.sha256,
            prompt: request.prompt,
            width: request.width,
            height: request.height,
            steps,
            seed: u64::from(request.seed),
            sampler: sampler.into(),
            scheduler: scheduler.into(),
            max_duration_ms: 600_000,
            components,
            reference_image_cid,
            placement: placement.clone(),
        };
        worker::validate_job(&spec)?;
        let job =
            ManifestBuilder::new(JobSpec::ImageGen(spec.clone())).sign_with(&self.identity)?;
        let hash = job.manifest_hash()?;
        let worker = ImageWorker {
            runtime: Runtime {
                executable: runtime.path,
                sha256: runtime.sha256,
                rpc: plan
                    .as_ref()
                    .map(|p| p.endpoints.clone())
                    .unwrap_or_default(),
                backend: plan.as_ref().map(|p| p.backend.clone()),
                max_vram_gib: config.max_vram_gib,
                diagnostics: false,
                placement: plan.as_ref().zip(placement.clone()).map(|(p, commitment)| {
                    RuntimePlacement {
                        commitment,
                        max_vram: p.max_vram.clone(),
                        devices: p.devices.clone(),
                    }
                }),
            },
            pre_spawn_verify,
            model: model.weights.path,
            components: paths,
            reference_image,
            state_dir: dir.path().to_path_buf(),
            identity: self.identity.clone(),
        };
        ensure!(!tx.is_closed(), "Image client cancelled");
        let (handle, mut events) = worker.execute(job).await?;
        let mut cancelled = false;
        let mut attach_failures = plan.as_ref().map(|p| p.proxy.attach_failures());
        let mut remote_losses = plan.as_ref().map(|p| p.proxy.remote_losses());
        let mut placement_confirmed = false;
        let mut artifact = None;
        let mut commitment = CommitmentAccumulator::new();
        let result = loop {
            let event = tokio::select! {
                biased;
                _ = tx.closed(), if !cancelled => {
                    cancelled = true;
                    handle.cancel();
                    continue;
                }
                _ = async { match &mut attach_failures {Some(rx)=>{let _=rx.changed().await;},None=>std::future::pending::<()>().await} }, if !cancelled => {cancelled=true;handle.cancel();continue;}
                _ = async { match &mut remote_losses {Some(rx)=>{let _=rx.changed().await;},None=>std::future::pending::<()>().await} }, if !cancelled => {cancelled=true;handle.cancel();continue;}
                event = events.next() => event.context("Worker ended without final receipt")?,
            };
            match event {
                JobEvent::Progress(progress) => {
                    if progress.fraction.is_some() {
                        self.update_activity("denoising", progress.fraction, None);
                    }
                    if let Some(plan) = &plan {
                        if progress.kind == "image_placement" {
                            placement_confirmed = plan.proxy.unattached_peers().is_empty();
                        }
                        if progress.fraction.is_some()
                            && (!placement_confirmed || !plan.proxy.unattached_peers().is_empty())
                        {
                            cancelled = true;
                            handle.cancel();
                        }
                    }

                    let _ = tx.try_send(json!({"type":"progress","fraction": progress.fraction,"message":progress.message}));
                }
                JobEvent::Output(chunk) => {
                    ensure!(
                        artifact.is_none() && chunk.kind == "image_artifact" && chunk.seq == 0,
                        "Unexpected image output"
                    );
                    artifact = Some(serde_json::from_slice::<ImageArtifact>(&chunk.data)?);
                    commitment.update(&chunk);
                }
                JobEvent::Final { result, .. } => break result,
                _ => bail!("Unexpected image event"),
            }
        };
        let receipt = handle.finish().await?;
        receipt.verify()?;
        let (committed, count) = commitment.finalize();
        ensure!(
            receipt.worker_pubkey == hex::encode(self.identity.verifying_key().to_bytes())
                && receipt.job_id_bytes() == Some(hash)
                && receipt.result == result
                && result.job_spec_hash == hash
                && result.output_commitment == committed
                && result.output_chunk_count == count
                && result.completion == Completion::Stop
                && !cancelled
                && !tx.is_closed(),
            "Image receipt failed binding or job cancelled"
        );
        if let Some(placement) = &placement {
            ensure!(
                placement_confirmed
                    && result.metrics.extra.get("image_placement_sha256")
                        == Some(&placement.plan_sha256)
                    && result.metrics.extra.get("image_block_counts")
                        == Some(
                            &placement
                                .block_counts
                                .iter()
                                .map(u32::to_string)
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                "Distributed block assignment was not verified"
            );
        }
        let artifact = artifact.context("Missing committed PNG")?;
        let store = ArtifactStore::new(dir.path().join("artifacts"))?;
        let path = store
            .get_blob_path(&BlobId::from_hex(&artifact.cid).context("Invalid artifact CID")?)
            .context("Missing PNG")?;
        let (measured, bytes) = ImageArtifact::from_png(&path, &spec)?;
        ensure!(artifact == measured, "Image integrity mismatch");
        ensure!(
            !tx.is_closed()
                && attach_failures.as_ref().is_none_or(|rx| *rx.borrow() == 0)
                && remote_losses.as_ref().is_none_or(|rx| *rx.borrow() == 0),
            "Image client cancelled or helper connection lost"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(json!({"type":"result","model":model.alias,"width":artifact.width,"height":artifact.height,
            "seed":request.seed,"cid":artifact.cid,"duration_ms":result.metrics.total_duration_ms,"data_url":format!("data:image/png;base64,{}",STANDARD.encode(bytes)),"route":if distributed {"distributed"} else {"local"},"block_counts":placement.as_ref().map(|p|&p.block_counts),"plan_sha256":placement.as_ref().map(|p|&p.plan_sha256)}))).await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_updates_cannot_provision_executables_or_supply_raw_model_paths() {
        for update in [
            json!({"action":"runtime","runtime":"/not-provisioned/sd-cli"}),
            json!({"action":"helper","runtime":"/not-provisioned/lumen-rpc-helper","device":"MTL0"}),
        ] {
            let update: ConfigUpdate = serde_json::from_value(update).unwrap();
            assert_eq!(
                update.check_provisioning().unwrap_err().to_string(),
                RUNTIME_PROVISIONING_ERROR
            );
        }
        assert!(serde_json::from_value::<ConfigUpdate>(json!({"action":"import","alias":"model","profile":"sd15","weights":"/not-selected/model.safetensors"})).is_err());
        assert!(serde_json::from_value::<ConfigUpdate>(
            json!({"action":"import","selection_id":"not-a-uuid"})
        )
        .is_err());
    }

    #[test]
    fn managed_auto_route_is_local_even_with_cluster_enabled() {
        for cluster_enabled in [false, true] {
            assert!(!resolve_image_route(ImageRoute::Auto, true, cluster_enabled).unwrap());
            assert!(!resolve_image_route(ImageRoute::Local, true, cluster_enabled).unwrap());
            assert!(resolve_image_route(ImageRoute::Distributed, true, cluster_enabled).is_err());
            assert_eq!(
                resolve_image_route(ImageRoute::Auto, false, cluster_enabled).unwrap(),
                cluster_enabled
            );
            assert!(!resolve_image_route(ImageRoute::Local, false, cluster_enabled).unwrap());
            assert_eq!(
                resolve_image_route(ImageRoute::Distributed, false, cluster_enabled).is_ok(),
                cluster_enabled
            );
        }
    }

    #[test]
    fn managed_install_requires_consent_and_never_accepts_asset_overrides() {
        for payload in [
            json!({"action":"install_managed_runtime"}),
            json!({"action":"install_managed_runtime","confirm_permission":false}),
        ] {
            let update: ConfigUpdate = serde_json::from_value(payload).unwrap();
            assert!(update.check_provisioning().is_err());
        }
        let accepted: ConfigUpdate = serde_json::from_value(
            json!({"action":"install_managed_runtime","confirm_permission":true}),
        )
        .unwrap();
        assert!(accepted.check_provisioning().is_ok());
        for field in ["runtime", "path", "url", "sha256", "filename"] {
            let mut payload = json!({"action":"install_managed_runtime","confirm_permission":true});
            payload[field] = json!("untrusted override");
            assert!(serde_json::from_value::<ConfigUpdate>(payload).is_err());
        }
        assert!(!Config::default().share_images);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disconnected_image_client_and_failed_backend_reap_process_and_release_slot() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let state = tempfile::tempdir().unwrap();
        ensure_private_dir(state.path()).unwrap();
        let identity = NodeIdentity::generate();
        let discovery = Arc::new(
            phase_net::Discovery::new_with_reachability(
                phase_net::DiscoveryConfig {
                    identity: Some(identity.clone()),
                    ..Default::default()
                },
                phase_net::ReachabilityConfig {
                    outbound_only: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let policy = Arc::new(
            PolicyEngine::load_or_default(Some(state.path().join("policy.toml")))
                .await
                .unwrap(),
        );
        let node_config =
            NodeConfigStore::load_or_default(Some(state.path().join("node.toml"))).unwrap();
        let queue = SlotQueue::new(Default::default(), || usize::MAX);
        let engine = Arc::new(ImageEngine::new(
            state.path().to_path_buf(),
            identity,
            queue.clone(),
            policy,
            node_config,
            None,
            ClusterContext {
                discovery,
                capacity: Arc::new(|| None),
                workload_gate: Default::default(),
            },
        ));
        let managed_status = engine.status_with(&Config {
            managed_runtime: true,
            ..Default::default()
        });
        assert_eq!(managed_status["distributed_ready"], json!(false));
        assert_eq!(managed_status["distributed_profiles"], json!([]));
        assert!(engine.status_with(&Config::default())["distributed_ready"].is_null());
        let runtime = state.path().join("fixture-runtime");
        let marker = state.path().join("started");
        let model = state.path().join("fixture-model");
        fs::write(&model, b"fixture weights").unwrap();
        for cancel in [true, false] {
            let script = format!(
                "#!/bin/sh\nprintf '%s' $$ > '{}'\n{}\n",
                marker.display(),
                if cancel {
                    "exec /bin/sleep 60"
                } else {
                    "exit 7"
                }
            );
            fs::write(&runtime, script).unwrap();
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            let config = Config {
                runtime: Some(PinnedFile {
                    path: runtime.clone(),
                    sha256: ArtifactStore::compute_blob_id(&runtime)
                        .unwrap()
                        .0
                        .to_string(),
                }),
                models: vec![Model {
                    alias: "fixture".into(),
                    profile: Profile::Sd15,
                    weights: PinnedFile {
                        path: model.clone(),
                        sha256: ArtifactStore::compute_blob_id(&model)
                            .unwrap()
                            .0
                            .to_string(),
                    },
                    text_encoder: None,
                    vae: None,
                }],
                ..Default::default()
            };
            save_config(state.path(), &config).unwrap();
            let mut events = engine
                .start(GenerateRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    model: "fixture".into(),
                    prompt: "test fixture".into(),
                    width: 64,
                    height: 64,
                    seed: 1,
                    reference_data_url: None,
                    execution: ImageRoute::Local,
                })
                .unwrap();
            let pid = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(pid) = fs::read_to_string(&marker) {
                        if pid.parse::<u32>().is_ok() {
                            break pid;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if cancel {
                assert!(queue.try_acquire_exclusive(QueueCaller::Local).is_none());
                drop(events);
            } else {
                let result = tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(event) = events.recv().await {
                        if event["type"] == "error" {
                            return event;
                        }
                    }
                    panic!("missing backend failure");
                })
                .await
                .unwrap();
                assert_eq!(result["type"], "error");
            }
            let permit = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(permit) = queue.try_acquire_exclusive(QueueCaller::Local) {
                        break permit;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(!std::process::Command::new("/bin/kill")
                .args(["-0", &pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success());
            assert!(!fs::read_dir(engine.scratch_dir())
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("lumen-job-")));
            fs::remove_file(&marker).unwrap();
            drop(permit);
        }
    }

    #[test]
    fn native_selection_is_private_and_one_use() {
        let dir = tempfile::tempdir().unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let id = uuid::Uuid::new_v4();
        let path = dir
            .path()
            .join(format!("lumen-selection-{}.json", id.simple()));
        let selection = json!({"alias":"model","profile":"sd15","weights":"/operator-selected/model.safetensors","text_encoder":null,"vae":null});
        crate::consumer::atomic_private_write(&path, &serde_json::to_vec(&selection).unwrap())
            .unwrap();
        assert_eq!(take_model_selection(dir.path(), id).unwrap().alias, "model");
        assert!(!path.exists());
        assert!(take_model_selection(dir.path(), id).is_err());
    }

    #[test]
    fn model_import_requires_supported_tensor_metadata_before_hashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.safetensors");
        let write_fixture = |header: Value| {
            let header = serde_json::to_vec(&header).unwrap();
            let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
            bytes.extend(header);
            bytes.extend([1, 2, 3, 4]);
            fs::write(&path, bytes).unwrap();
        };
        write_fixture(json!({"weight":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}));
        let pinned = PinnedFile::import_model(path.clone()).unwrap();
        assert_eq!(
            pinned.sha256,
            ArtifactStore::compute_blob_id(&path).unwrap().0.to_string()
        );
        write_fixture(json!({"weight":{"dtype":"unsupported","shape":[1],"data_offsets":[0,4]}}));
        assert!(PinnedFile::import_model(path.clone()).is_err());
        write_fixture(json!({"weight":{"dtype":"F32","shape":[2],"data_offsets":[0,4]}}));
        assert!(PinnedFile::import_model(path).is_err());
        assert!(PinnedFile::import_model(dir.path().join("not-a-model.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn config_preserves_private_operator_pins_but_rejects_public_and_linked_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let path = dir.path().join("lumen-config.json");
        let config = json!({"runtime":{"path":"/operator-pinned/sd-cli","sha256":"a".repeat(64)},"models":[],
            "helper":{"binary":{"path":"/operator-pinned/helper","sha256":"b".repeat(64)},"device":"MTL0"},"share_images":true});
        crate::consumer::atomic_private_write(&path, &serde_json::to_vec(&config).unwrap())
            .unwrap();
        let loaded = read_config(dir.path()).unwrap();
        assert!(loaded.runtime.is_some() && loaded.helper.is_some() && loaded.share_images);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_config(dir.path()).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let linked = dir.path().join("linked.json");
        fs::hard_link(&path, &linked).unwrap();
        assert!(read_config(dir.path()).is_err());
        fs::remove_file(&linked).unwrap();
        fs::rename(&path, &linked).unwrap();
        symlink(&linked, &path).unwrap();
        assert!(read_config(dir.path()).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&linked, &path).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_config(dir.path()).is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn reference_payload_checks_scheme_and_size_before_planning() {
        assert_eq!(
            reference_payload("data:image/png;base64,AAAA").unwrap(),
            "AAAA"
        );
        assert!(reference_payload("not an image").is_err());
        assert!(reference_payload("data:image/png;base64,").is_err());
        let oversized = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_IMAGE.div_ceil(3) * 4 + 1)
        );
        assert!(reference_payload(&oversized).is_err());
    }
}
