use anyhow::{bail, ensure, Context, Result};
use async_stream::stream;
use bytes::Bytes;
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_protocol::{
    CommitmentAccumulator, Completion, ImageGenJobSpec, ImageGenPlacement, ImageGenProfile,
    JobEvent, JobHandle, JobHandleProducer, JobId, JobMetrics, JobResult, JobSpec, JobSpecKind,
    JobStream, OutputChunk, ProgressUpdate, SignedManifest, Worker, WorkerError,
};
use phase_receipt::ReceiptBuilder;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Cursor,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, sync::mpsc};

const MAX_PNG_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Runtime {
    pub executable: PathBuf,
    pub sha256: String,
    pub rpc: Vec<SocketAddr>,
    pub backend: Option<String>,
    pub max_vram_gib: u32,
    pub diagnostics: bool,
    pub placement: Option<RuntimePlacement>,
}
#[derive(Clone, Debug)]
pub struct RuntimePlacement {
    pub commitment: ImageGenPlacement,
    pub max_vram: String,
    pub devices: String,
}
impl RuntimePlacement {
    fn counts_arg(&self) -> String {
        self.commitment
            .block_counts
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

impl Runtime {
    pub fn verify(&self) -> Result<()> {
        ensure!(
            self.executable.is_absolute(),
            "SD CLI must have an absolute path"
        );
        ensure!(self.executable.is_file(), "SD CLI is not a file");
        ensure!(
            self.rpc
                .iter()
                .all(|addr| addr.ip().is_loopback() && addr.port() != 0),
            "RPC endpoints must be nonzero loopback sockets backed by trusted tunnels"
        );
        ensure!(self.rpc.len() <= 8, "at most eight RPC endpoints");
        ensure!(
            (1..=256).contains(&self.max_vram_gib),
            "invalid VRAM budget"
        );
        if let Some(backend) = &self.backend {
            ensure!(
                !backend.is_empty()
                    && backend.len() <= 256
                    && backend
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-,=&".contains(&b)),
                "invalid backend assignment"
            );
        }
        verify_file(&self.executable, &self.sha256)?;
        Ok(())
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        cmd.kill_on_drop(true).stdin(Stdio::null()).env_clear();
        for key in [
            "HOME",
            "TMPDIR",
            "TMP",
            "TEMP",
            "SystemRoot",
            "WINDIR",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        #[cfg(unix)]
        cmd.env("PATH", "/usr/bin:/bin");
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        if !self.rpc.is_empty() {
            let endpoints = self.rpc.iter().map(ToString::to_string).collect::<Vec<_>>();
            cmd.arg("--rpc-servers").arg(endpoints.join(","));
        }
        cmd
    }

    fn generate_command(
        &self,
        model: &Path,
        components: Option<&ComponentPaths>,
        spec: &ImageGenJobSpec,
        output: &Path,
        prompt_file: &Path,
        reference: Option<&Path>,
    ) -> Command {
        let mut cmd = self.command();
        cmd.arg("-M").arg("img_gen");
        if let Some(paths) = components {
            cmd.arg("--diffusion-model")
                .arg(model)
                .arg("--llm")
                .arg(&paths.text_encoder)
                .arg("--vae")
                .arg(&paths.vae)
                .arg("--cfg-scale")
                .arg("1.0");
            if spec
                .components
                .as_ref()
                .is_some_and(|c| c.profile == ImageGenProfile::QwenImage21Turbo)
            {
                cmd.arg("--sigmas").arg("qwen-image-2.1-turbo");
            }
        } else {
            cmd.arg("-m").arg(model);
        }
        if spec.scheduler != "model_default" {
            cmd.arg("--scheduler").arg(&spec.scheduler);
        }
        if let Some(reference) = reference {
            cmd.arg("--ref-image").arg(reference);
        }
        cmd.arg("--prompt-file")
            .arg(prompt_file)
            .arg("-W")
            .arg(spec.width.to_string())
            .arg("-H")
            .arg(spec.height.to_string())
            .arg("--steps")
            .arg(spec.steps.to_string())
            .arg("--seed")
            .arg(spec.seed.to_string())
            .arg("--sampling-method")
            .arg(&spec.sampler)
            .arg("--batch-count")
            .arg("1")
            .arg("--max-vram")
            .arg(
                self.placement
                    .as_ref()
                    .map(|p| p.max_vram.clone())
                    .unwrap_or_else(|| self.max_vram_gib.to_string()),
            )
            .arg("-o")
            .arg(output);
        // The pinned GGML RPC backend does not reliably advertise remote
        // flash-attention support. Use the ordinary attention implementation
        // for this trusted lab path until backend capability parity is proven.
        if let Some(placement) = &self.placement {
            cmd.env("LUCID_LUMEN_BLOCK_COUNTS", placement.counts_arg())
                .env("LUCID_LUMEN_MANAGED", "1")
                .stdin(Stdio::piped())
                .env("LUCID_LUMEN_DEVICE_NAMES", &placement.devices)
                .arg("--auto-fit")
                .arg("off");
        }
        if !self.rpc.is_empty() {
            cmd.arg("--flash-attn").arg("off");
        }
        if let Some(backend) = &self.backend {
            cmd.arg("--backend")
                .arg(backend)
                .arg("--split-mode")
                .arg("layer");
        }
        cmd.stdout(if self.diagnostics {
            Stdio::inherit()
        } else {
            Stdio::piped()
        });
        cmd.stderr(if self.diagnostics {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
        cmd
    }
}

/// Create scratch space with private permissions at creation time,
/// independent of the caller's umask.
pub fn private_tempdir_in(parent: &Path, prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

/// Explicitly reap a spawned backend before returning its resource lease.
pub async fn kill_and_reap(child: &mut tokio::process::Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    Ok(())
}

/// A version check is a subprocess too: bound both its bytes and its lifetime,
/// and reap it explicitly on failure rather than dropping an output future.
pub async fn verify_runtime_abi(
    mut command: Command,
    expected: &[u8],
    limit: Duration,
) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let result = tokio::time::timeout(limit, async {
        let stdout = child
            .stdout
            .take()
            .context("Missing runtime probe stdout")?;
        let mut output = Vec::new();
        stdout
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut output)
            .await?;
        ensure!(output == expected, "Runtime ABI mismatch");
        ensure!(child.wait().await?.success(), "Runtime probe failed");
        Ok::<_, anyhow::Error>(())
    })
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        other => {
            kill_and_reap(&mut child).await?;
            other.context("Runtime probe timed out")?
        }
    }
}

async fn wait_for_backend(
    child: &mut tokio::process::Child,
    producer: &mut JobHandleProducer,
    limit: Duration,
) -> Result<std::process::ExitStatus> {
    let outcome = tokio::select! {
        biased;
        _ = producer.cancelled() => Err(anyhow::anyhow!("generation cancelled")),
        result = child.wait() => result.context("Wait for SD CLI"),
        _ = tokio::time::sleep(limit) => Err(anyhow::anyhow!("generation deadline exceeded")),
    };
    if outcome.is_err() {
        kill_and_reap(child).await?;
    }
    outcome
}

// A dropped worker stream must not detach a progress reader.
struct ProgressDrain(Option<tokio::task::JoinHandle<()>>);
impl Drop for ProgressDrain {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}
impl ProgressDrain {
    async fn finish(mut self) {
        if let Some(task) = self.0.as_mut() {
            if tokio::time::timeout(Duration::from_secs(2), &mut *task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        self.0 = None;
    }
}

pub fn verify_file(path: &Path, expected: &str) -> Result<()> {
    let expected = BlobId::from_hex(expected).context("expected lowercase SHA-256")?;
    let (actual, _) = ArtifactStore::compute_blob_id(path)?;
    ensure!(
        actual == expected,
        "SHA-256 mismatch for {}",
        path.display()
    );
    Ok(())
}

pub fn validate_job(spec: &ImageGenJobSpec) -> Result<()> {
    ensure!(
        BlobId::from_hex(&spec.model_cid).is_some(),
        "invalid model CID"
    );
    ensure!(
        !spec.prompt.trim().is_empty() && spec.prompt.len() <= 4096 && !spec.prompt.contains('\0'),
        "prompt must be 1–4096 UTF-8 bytes"
    );
    for dimension in [spec.width, spec.height] {
        ensure!(
            (64..=1024).contains(&dimension) && dimension % 64 == 0,
            "image dimensions must be multiples of 64 in 64..=1024"
        );
    }
    ensure!((1..=50).contains(&spec.steps), "steps must be in 1..=50");
    ensure!(spec.seed <= i64::MAX as u64, "seed out of range");
    match spec.components.as_ref() {
        None => ensure!(
            spec.sampler == "euler_a" && spec.scheduler == "discrete",
            "full checkpoint requires euler_a with discrete scheduling"
        ),
        Some(components) => {
            ensure!(
                BlobId::from_hex(&components.text_encoder_cid).is_some()
                    && BlobId::from_hex(&components.vae_cid).is_some(),
                "invalid component CID"
            );
            ensure!(
                spec.sampler == "euler" && spec.scheduler == "model_default",
                "distilled model requires Euler and model-specific scheduling"
            );
            if components.profile == ImageGenProfile::QwenImage21Turbo {
                ensure!(
                    spec.steps == 8,
                    "Qwen Turbo requires its fixed eight-step schedule"
                );
            }
        }
    }
    if let Some(cid) = &spec.reference_image_cid {
        ensure!(
            BlobId::from_hex(cid).is_some(),
            "invalid reference image CID"
        );
        ensure!(
            spec.components
                .as_ref()
                .is_some_and(|c| c.profile == ImageGenProfile::Flux3Klein),
            "reference editing requires FLUX.3 Klein"
        );
    }
    if let Some(placement) = &spec.placement {
        ensure!(
            BlobId::from_hex(&placement.plan_sha256).is_some()
                && (2..=9).contains(&placement.block_counts.len())
                && placement
                    .block_counts
                    .iter()
                    .all(|count| *count > 0 && *count <= 128)
                && placement
                    .block_counts
                    .iter()
                    .map(|&count| u64::from(count))
                    .sum::<u64>()
                    <= 128,
            "Invalid distributed placement commitment"
        );
        ensure!(
            spec.components
                .as_ref()
                .is_some_and(|c| c.profile == ImageGenProfile::QwenImage21Turbo),
            "Unqualified distributed profile"
        );
    }
    ensure!(
        (1_000..=600_000).contains(&spec.max_duration_ms),
        "invalid deadline"
    );
    Ok(())
}

/// Validate a single PNG reference and bind the actual decoded file bytes.
pub fn read_reference_png(path: &Path, cid: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_PNG_BYTES,
        "invalid reference size/type"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_PNG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_PNG_BYTES && BlobId::from_content(&bytes).as_str() == cid,
        "reference CID mismatch"
    );
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_limits(png::Limits {
        bytes: 32 * 1024 * 1024,
    });
    let mut reader = decoder.read_info()?;
    let (width, height) = reader.info().size();
    ensure!(
        (1..=2048).contains(&width)
            && (1..=2048).contains(&height)
            && reader.info().animation_control.is_none(),
        "reference must be a single PNG up to 2048×2048"
    );
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .context("invalid reference dimensions")?
    ];
    reader.next_frame(&mut pixels)?;
    reader.finish()?;
    Ok(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageArtifact {
    pub cid: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub mime: String,
}

impl ImageArtifact {
    pub fn from_png(path: &Path, spec: &ImageGenJobSpec) -> Result<(Self, Vec<u8>)> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_PNG_BYTES,
            "invalid PNG size/type"
        );
        use std::io::Read;
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_PNG_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_PNG_BYTES, "PNG is too large");
        let mut decoder = png::Decoder::new(Cursor::new(&bytes));
        decoder.set_limits(png::Limits {
            bytes: 32 * 1024 * 1024,
        });
        let mut reader = decoder.read_info().context("invalid PNG header")?;
        let (width, height) = reader.info().size();
        ensure!(
            (width, height) == (spec.width, spec.height),
            "unexpected image dimensions"
        );
        let mut pixels = vec![
            0;
            reader
                .output_buffer_size()
                .context("invalid PNG output size")?
        ];
        reader
            .next_frame(&mut pixels)
            .context("PNG decoding failed")?;
        reader.finish().context("incomplete PNG")?;
        let artifact = Self {
            cid: BlobId::from_content(&bytes).to_string(),
            size_bytes: bytes.len() as u64,
            width,
            height,
            mime: "image/png".to_string(),
        };
        Ok((artifact, bytes))
    }

    pub fn chunk(&self) -> Result<OutputChunk> {
        Ok(OutputChunk {
            kind: "image_artifact".to_string(),
            seq: 0,
            data: Bytes::from(serde_json::to_vec(self)?),
        })
    }
}

#[derive(Clone)]
pub struct ComponentPaths {
    pub text_encoder: PathBuf,
    pub vae: PathBuf,
}

/// Engine-owned verification hook for a managed distribution. The worker
/// invokes it after model/reference preparation, immediately before spawn.
pub type RuntimePreflight = Arc<dyn Fn(&Runtime) -> Result<()> + Send + Sync>;

/// Local, explicit operator-owned runtime. It does not accept network jobs.
#[derive(Clone)]
pub struct ImageWorker {
    pub runtime: Runtime,
    pub pre_spawn_verify: Option<RuntimePreflight>,
    pub model: PathBuf,
    pub components: Option<ComponentPaths>,
    pub reference_image: Option<PathBuf>,
    pub state_dir: PathBuf,
    pub identity: NodeIdentity,
}

impl ImageWorker {
    async fn generate(
        &self,
        spec: &ImageGenJobSpec,
        producer: &mut JobHandleProducer,
        progress: mpsc::Sender<ProgressUpdate>,
    ) -> Result<ImageArtifact> {
        let runtime = self.runtime.clone();
        let model = self.model.clone();
        let expected = spec.model_cid.clone();
        let component_paths = self.components.clone();
        let component_cids = spec.components.clone();
        tokio::task::spawn_blocking(move || {
            runtime.verify()?;
            verify_file(&model, &expected)?;
            match (component_paths, component_cids) {
                (None, None) => Ok(()),
                (Some(paths), Some(cids)) => {
                    verify_file(&paths.text_encoder, &cids.text_encoder_cid)?;
                    verify_file(&paths.vae, &cids.vae_cid)
                }
                _ => bail!("component paths and signed identities do not match"),
            }
        })
        .await??;
        ensure!(
            spec.placement.as_ref() == self.runtime.placement.as_ref().map(|p| &p.commitment),
            "Signed/runtime placement mismatch"
        );
        if self.runtime.placement.is_some() {
            ensure!(
                !self.runtime.rpc.is_empty() && !self.runtime.diagnostics,
                "Distributed placement needs leased devices and structured events"
            );
            let mut probe = Command::new(&self.runtime.executable);
            probe
                .arg("--lumen-placement-version")
                .current_dir(&self.state_dir)
                .env_clear()
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            verify_runtime_abi(probe, b"LUCID_LUMEN_PLACEMENT_V1\n", Duration::from_secs(5))
                .await?;
        }
        let dir = private_tempdir_in(&self.state_dir, "lumen-run-")?;
        let output = dir.path().join("image.png");
        // Never expose the prompt in the runtime command line or raw diagnostics.
        use std::io::Write;
        let mut prompt_file = tempfile::NamedTempFile::new_in(dir.path())?;
        prompt_file.write_all(spec.prompt.as_bytes())?;
        let prompt_file = prompt_file.into_temp_path();
        let reference = match (&self.reference_image, &spec.reference_image_cid) {
            (None, None) => None,
            (Some(path), Some(cid)) => {
                let bytes = read_reference_png(path, cid)?;
                let path = dir.path().join("reference.png");
                fs::write(&path, bytes)?;
                Some(path)
            }
            _ => bail!("reference path and signed CID do not match"),
        };
        if producer.is_cancelled() {
            bail!("generation cancelled");
        }
        // Verify the binary again at the execution boundary, including all
        // companion files for a managed distribution. Model hashing, model
        // activation and scratch preparation have already completed.
        let runtime = self.runtime.clone();
        let preflight = self.pre_spawn_verify.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(verify) = preflight {
                verify(&runtime)
            } else {
                runtime.verify()
            }
        })
        .await??;
        ensure!(!producer.is_cancelled(), "generation cancelled");
        let mut child = self
            .runtime
            .generate_command(
                &self.model,
                self.components.as_ref(),
                spec,
                &output,
                &prompt_file,
                reference.as_deref(),
            )
            .current_dir(dir.path())
            .spawn()
            .context("start SD CLI")?;
        let _lifeline = child.stdin.take();
        let observed_plan = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let expected_plan = self
            .runtime
            .placement
            .as_ref()
            .map(|p| format!("LUCID_LUMEN_PLAN_V1:{}", p.counts_arg()));
        let drain = ProgressDrain(child.stdout.take().map(|mut stdout| {
            let steps = spec.steps;
            let observed_plan = observed_plan.clone();
            let expected_plan = expected_plan.clone();
            tokio::spawn(async move {
                let mut bytes = [0u8; 4096];
                let mut line = Vec::new();
                let mut sampling = false;
                let mut last = 0;
                while let Ok(n) = stdout.read(&mut bytes).await {
                    if n == 0 {
                        break;
                    }
                    for byte in &bytes[..n] {
                        if matches!(byte, b'\r' | b'\n') {
                            let text = String::from_utf8_lossy(&line);
                            if expected_plan
                                .as_ref()
                                .is_some_and(|expected| text.trim() == expected)
                                && !observed_plan.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                let _ = progress.try_send(ProgressUpdate {
                                    kind: "image_placement".into(),
                                    fraction: None,
                                    message: Some("Verified distributed block assignment".into()),
                                });
                            }
                            if text.contains("sampling started") {
                                sampling = true;
                            }
                            if sampling {
                                if let Some(step) =
                                    sampling_step(&text, steps).filter(|step| *step > last)
                                {
                                    last = step;
                                    let _ = progress.try_send(ProgressUpdate {
                                        kind: "image_generation".into(),
                                        fraction: Some(step as f32 / steps as f32),
                                        message: Some(format!("Denoising {step}/{steps}")),
                                    });
                                }
                            }
                            line.clear();
                        } else if line.len() < 4096 {
                            line.push(*byte);
                        }
                    }
                }
            })
        }));
        let status = wait_for_backend(
            &mut child,
            producer,
            Duration::from_millis(spec.max_duration_ms),
        )
        .await;
        drain.finish().await;
        let status = status?;
        ensure!(!producer.is_cancelled(), "generation cancelled");
        ensure!(
            status.success(),
            "SD CLI exited with {status}; use --diagnostics to inspect"
        );
        ensure!(
            self.runtime.placement.is_none()
                || observed_plan.load(std::sync::atomic::Ordering::SeqCst),
            "Distributed runtime did not confirm exact block placement"
        );
        let (artifact, bytes) = ImageArtifact::from_png(&output, spec)?;
        let store = ArtifactStore::new(self.state_dir.join("artifacts"))?;
        if let (Some(path), Some(cid)) = (&reference, &spec.reference_image_cid) {
            let reference_bytes = read_reference_png(path, cid)?;
            ensure!(
                store.add_blob(&reference_bytes)?.as_str() == cid,
                "reference store mismatch"
            );
        }
        let id = store.add_blob(&bytes)?;
        ensure!(id.as_str() == artifact.cid, "stored artifact CID mismatch");
        Ok(artifact)
    }
}

// Only parse numeric progress; never forward raw runtime diagnostics.
fn sampling_step(line: &str, total: u32) -> Option<u32> {
    let text = line.trim();
    if !text.starts_with('|') || !text.contains("s/it") && !text.contains("it/s") {
        return None;
    }
    let (_, tail) = text.rsplit_once('|')?;
    let (step, count) = tail.split_whitespace().next()?.split_once('/')?;
    let step = step.parse::<u32>().ok()?;
    (count.parse::<u32>().ok()? == total && step <= total).then_some(step)
}

impl Worker for ImageWorker {
    fn supported_kinds(&self) -> &[JobSpecKind] {
        &[JobSpecKind::ImageGen]
    }

    async fn execute(
        &self,
        job: SignedManifest<JobSpec>,
    ) -> Result<(JobHandle, JobStream), WorkerError> {
        job.verify()
            .map_err(|e| WorkerError::BadManifest(e.to_string()))?;
        if job.signer_pubkey != hex::encode(self.identity.verifying_key().to_bytes()) {
            return Err(WorkerError::BadManifest(
                "local signer required".to_string(),
            ));
        }
        let hash = job
            .manifest_hash()
            .map_err(|e| WorkerError::BadManifest(e.to_string()))?;
        let spec = match job.payload {
            JobSpec::ImageGen(spec) => spec,
            other => return Err(WorkerError::Unsupported { kind: other.kind() }),
        };
        validate_job(&spec).map_err(|e| WorkerError::BadManifest(e.to_string()))?;
        let worker = self.clone();
        let (handle, mut producer) = JobHandle::new(JobId(hash));
        let stream: JobStream = Box::pin(stream! {
            let started = Instant::now();
            yield JobEvent::Progress(ProgressUpdate {
                kind: "image_generation".to_string(),
                fraction: None,
                message: Some("Verifying model and generating image".to_string()),
            });
            let mut acc = CommitmentAccumulator::new();
            let outcome = {
                let (tx, mut rx) = mpsc::channel(16);
                let generation = worker.generate(&spec, &mut producer, tx);
                tokio::pin!(generation);
                loop {
                    tokio::select! {
                        result = &mut generation => break result,
                        Some(update) = rx.recv() => yield JobEvent::Progress(update),
                    }
                }
            };
            let (completion, error) = match outcome.and_then(|artifact| artifact.chunk()) {
                Ok(chunk) => {
                    acc.update(&chunk);
                    yield JobEvent::Output(chunk);
                    (Completion::Stop, None)
                }
                Err(error) => {
                    let completion = if producer.is_cancelled() {
                        Completion::Cancelled
                    } else {
                        Completion::Error
                    };
                    (completion, Some(error.to_string()))
                }
            };
            let (output_commitment, output_chunk_count) = acc.finalize();
            let mut metrics = JobMetrics {
                total_duration_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                ..Default::default()
            };
            metrics.extra.insert("runtime_sha256".to_string(), worker.runtime.sha256.clone());
            if completion==Completion::Stop {
                if let Some(placement)=&worker.runtime.placement {
                    metrics.extra.insert("image_placement_sha256".into(),placement.commitment.plan_sha256.clone());
                    metrics.extra.insert("image_block_counts".into(),placement.counts_arg());
                }
            }
            if let Some(backend) = &worker.runtime.backend {
                metrics.extra.insert("requested_backend".to_string(), backend.clone());
            }
            let result = JobResult {
                job_spec_hash: hash, output_commitment, output_chunk_count, completion,
                resumption: None, metrics,
            };
            if let Ok(receipt) = ReceiptBuilder::new(result.clone(), hash).sign_with(&worker.identity) {
                producer.deliver_receipt(receipt);
            }
            yield JobEvent::Final { result, error };
        });
        Ok((handle, stream))
    }
}

#[cfg(test)]
mod progress_tests {
    use super::sampling_step;
    #[cfg(unix)]
    #[tokio::test]
    async fn execution_preflight_rejects_changed_companion_before_spawn() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        let state = tempfile::tempdir().unwrap();
        let executable = state.path().join("fixture-sd-cli");
        let marker = state.path().join("spawned");
        let script = format!("#!/bin/sh\nprintf ran > '{}'\nexit 7\n", marker.display());
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let model = state.path().join("model");
        fs::write(&model, b"test fixture weights").unwrap();
        let companion = state.path().join("companion");
        fs::write(&companion, b"verified test fixture").unwrap();
        let companion_pin = ArtifactStore::compute_blob_id(&companion)
            .unwrap()
            .0
            .to_string();
        // The binary and model still match their pins; the companion no longer does.
        fs::write(&companion, b"changed test fixture").unwrap();
        let verified = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = verified.clone();
        let scratch_state = state.path().to_path_buf();
        let worker = ImageWorker {
            runtime: Runtime {
                executable: executable.clone(),
                sha256: ArtifactStore::compute_blob_id(&executable)
                    .unwrap()
                    .0
                    .to_string(),
                rpc: Vec::new(),
                backend: None,
                max_vram_gib: 8,
                diagnostics: false,
                placement: None,
            },
            pre_spawn_verify: Some(Arc::new(move |runtime| {
                // The hook runs after scratch preparation and before spawning.
                assert!(fs::read_dir(&scratch_state)?.any(|entry| {
                    entry.is_ok_and(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("lumen-run-")
                    })
                }));
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                runtime.verify()?;
                verify_file(&companion, &companion_pin)
            })),
            model: model.clone(),
            components: None,
            reference_image: None,
            state_dir: state.path().to_path_buf(),
            identity: NodeIdentity::generate(),
        };
        let spec = ImageGenJobSpec {
            model_cid: ArtifactStore::compute_blob_id(&model)
                .unwrap()
                .0
                .to_string(),
            prompt: "test fixture".into(),
            width: 64,
            height: 64,
            steps: 4,
            seed: 42,
            sampler: "euler_a".into(),
            scheduler: "discrete".into(),
            max_duration_ms: 3000,
            components: None,
            reference_image_cid: None,
            placement: None,
        };
        let (_handle, mut producer) = JobHandle::new(JobId([0; 32]));
        let (progress, _) = mpsc::channel(8);
        let error = worker
            .generate(&spec, &mut producer, progress)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"));
        assert!(verified.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!marker.exists());
        assert!(!fs::read_dir(state.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("lumen-run-")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_timeout_and_crash_reap_backend() {
        use super::*;
        for (script, cancel, limit) in [
            ("exec /bin/sleep 60", true, Duration::from_secs(5)),
            ("exec /bin/sleep 60", false, Duration::from_millis(50)),
            ("exit 7", false, Duration::from_secs(5)),
        ] {
            let (handle, mut producer) = JobHandle::new(JobId([0; 32]));
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            if cancel {
                handle.cancel();
            }
            let result = wait_for_backend(&mut child, &mut producer, limit).await;
            match script {
                "exit 7" => assert_eq!(result.unwrap().code(), Some(7)),
                _ => assert!(result.is_err()),
            }
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_bounds_stdout_and_timeout() {
        use super::*;
        let mut correct = Command::new("/bin/sh");
        correct.args(["-c", "printf 'EXPECTED'"]);
        verify_runtime_abi(correct, b"EXPECTED", Duration::from_secs(2))
            .await
            .unwrap();
        let mut overlong = Command::new("/bin/sh");
        overlong.args(["-c", "printf 'EXPECTED-and-more'; exec /bin/sleep 60"]);
        assert!(
            verify_runtime_abi(overlong, b"EXPECTED", Duration::from_secs(2))
                .await
                .is_err()
        );
        let mut timeout = Command::new("/bin/sh");
        timeout.args(["-c", "exec /bin/sleep 60"]);
        assert!(
            verify_runtime_abi(timeout, b"EXPECTED", Duration::from_millis(50))
                .await
                .is_err()
        );
    }

    #[test]
    fn numeric_denoising_progress_does_not_forward_raw_logs() {
        assert_eq!(sampling_step("  |======>  | 2/8 - 1.20s/it", 8), Some(2));
        assert_eq!(sampling_step("  |####| 8/8 - 4.0GB/s", 8), None);
        assert_eq!(sampling_step("  |====| 9/8 - 1s/it", 8), None);
        assert_eq!(sampling_step("  |====| 5/10 - 1s/it", 8), None);
        assert_eq!(sampling_step("prompt: private prompt", 8), None);
    }
}
