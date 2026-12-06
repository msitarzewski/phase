#![deny(unsafe_code)]

mod tunnel;
use lumend::worker;

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use futures_util::StreamExt;
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::NodeIdentity;
use phase_manifest::ManifestBuilder;
use phase_protocol::{
    CommitmentAccumulator, Completion, ImageGenComponents, ImageGenJobSpec, ImageGenProfile,
    JobEvent, JobResult, JobSpec, SignedManifest, SignedReceipt, Worker,
};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use worker::{ComponentPaths, ImageArtifact, ImageWorker, Runtime};

#[derive(Parser)]
#[command(about = "LUMEN CLI-only image generation prototype")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args)]
struct RuntimeArgs {
    /// Absolute path to a trusted, pinned stable-diffusion.cpp sd-cli.
    #[arg(long)]
    runtime: PathBuf,
    /// SHA-256 of the selected executable.
    #[arg(long)]
    runtime_sha256: String,
    /// Optional explicitly configured loopback RPC tunnel (repeatable).
    #[arg(long)]
    rpc: Vec<SocketAddr>,
    /// Backend assignment from 'devices', e.g. diffusion=MTL0&RPC0,te=MTL0,vae=MTL0.
    #[arg(long)]
    backend: Option<String>,
    /// Per-device budget in GiB.
    #[arg(long, default_value_t = 8)]
    max_vram_gib: u32,
    /// Stream raw backend diagnostics (may include prompt content and precede JSON).
    #[arg(long)]
    diagnostics: bool,
}

impl From<RuntimeArgs> for Runtime {
    fn from(args: RuntimeArgs) -> Self {
        Self {
            executable: args.runtime,
            sha256: args.runtime_sha256,
            rpc: args.rpc,
            backend: args.backend,
            max_vram_gib: args.max_vram_gib,
            diagnostics: args.diagnostics,
            placement: None,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModelProfile {
    Sd15,
    #[value(name = "flux3-klein")]
    Flux3Klein,
    #[value(name = "qwen-image-2.1-turbo")]
    QwenImage21Turbo,
}

#[derive(Args)]
struct Generate {
    #[command(flatten)]
    runtime: RuntimeArgs,
    /// Dedicated private prototype state directory.
    #[arg(long)]
    state_dir: PathBuf,
    /// Local full checkpoint or standalone diffusion model.
    #[arg(long)]
    model: PathBuf,
    /// Expected model SHA-256, from a source you trust.
    #[arg(long)]
    model_sha256: String,
    /// Reviewed model/sampling profile.
    #[arg(long, value_enum, default_value = "sd15")]
    profile: ModelProfile,
    #[arg(long)]
    text_encoder: Option<PathBuf>,
    #[arg(long)]
    text_encoder_sha256: Option<String>,
    #[arg(long)]
    vae: Option<PathBuf>,
    #[arg(long)]
    vae_sha256: Option<String>,
    #[arg(
        long,
        required_unless_present = "prompt_file",
        conflicts_with = "prompt_file",
        allow_hyphen_values = true
    )]
    prompt: Option<String>,
    /// Optional PNG reference for FLUX.3 Klein editing.
    #[arg(long, requires = "reference_image_sha256")]
    reference_image: Option<PathBuf>,
    #[arg(long, requires = "reference_image")]
    reference_image_sha256: Option<String>,
    /// Read a bounded prompt from a local file instead of exposing it in argv.
    #[arg(long, conflicts_with = "prompt")]
    prompt_file: Option<PathBuf>,
    /// Emit newline-delimited machine-readable progress and result events.
    #[arg(long, conflicts_with = "diagnostics")]
    events: bool,
    /// Cancel the job when the parent closes stdin.
    #[arg(long)]
    cancel_on_stdin_eof: bool,
    #[arg(long, default_value_t = 512)]
    width: u32,
    #[arg(long, default_value_t = 512)]
    height: u32,
    #[arg(long)]
    steps: Option<u32>,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    #[arg(long, default_value_t = 300)]
    timeout_secs: u64,
}

#[derive(Subcommand)]
enum Commands {
    /// Confirm local or explicitly tunnelled backend devices.
    Devices(RuntimeArgs),
    /// Generate exactly one image and save a signed local run bundle.
    Generate(Box<Generate>),
    /// Print this prototype's persistent Phase peer identity.
    PeerId {
        #[arg(long)]
        state_dir: PathBuf,
    },
    /// Admit one explicitly trusted peer to a local RPC helper via Phase.
    RpcServe {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        listen: String,
        #[arg(long)]
        allow_peer: phase_net::PeerId,
        #[arg(long)]
        target: SocketAddr,
    },
    /// Expose an authenticated remote Phase RPC tunnel on local loopback.
    RpcForward {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        peer: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Verify a previously generated image and receipt against the local identity.
    Verify {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        run: PathBuf,
    },
}

fn prepare_state(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(path)
            .context("create private state directory (parent must exist)")?;
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "state directory must be a real directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "state directory must be private (0700)"
        );
    }
    Ok(path.canonicalize()?)
}

async fn devices(args: RuntimeArgs) -> Result<()> {
    let runtime = Runtime::from(args);
    runtime.verify()?;
    let mut child = runtime
        .command()
        .arg("--list-devices")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    match tokio::time::timeout(Duration::from_secs(120), child.wait()).await {
        Ok(status) => ensure!(status?.success(), "device probe failed"),
        Err(_) => {
            child.kill().await?;
            bail!("device probe timed out");
        }
    }
    Ok(())
}

async fn generate(args: Generate) -> Result<()> {
    let state = prepare_state(&args.state_dir)?;
    let identity = NodeIdentity::load_or_create(&state.join("identity.key"))?;
    let (paths, components, sampler, scheduler, default_steps) = match args.profile {
        ModelProfile::Sd15 => {
            ensure!(
                args.text_encoder.is_none()
                    && args.text_encoder_sha256.is_none()
                    && args.vae.is_none()
                    && args.vae_sha256.is_none(),
                "SD 1.5 full checkpoint does not take external components"
            );
            (None, None, "euler_a", "discrete", 20)
        }
        ModelProfile::Flux3Klein | ModelProfile::QwenImage21Turbo => {
            let (profile, steps) = match args.profile {
                ModelProfile::Flux3Klein => (ImageGenProfile::Flux3Klein, 16),
                ModelProfile::QwenImage21Turbo => (ImageGenProfile::QwenImage21Turbo, 8),
                ModelProfile::Sd15 => unreachable!(),
            };
            let paths = ComponentPaths {
                text_encoder: args
                    .text_encoder
                    .context("--text-encoder required")?
                    .canonicalize()?,
                vae: args.vae.context("--vae required")?.canonicalize()?,
            };
            let components = ImageGenComponents {
                text_encoder_cid: args
                    .text_encoder_sha256
                    .context("--text-encoder-sha256 required")?,
                vae_cid: args.vae_sha256.context("--vae-sha256 required")?,
                profile,
            };
            (
                Some(paths),
                Some(components),
                "euler",
                "model_default",
                steps,
            )
        }
    };
    let prompt = match (args.prompt, args.prompt_file) {
        (Some(prompt), None) => prompt,
        (None, Some(path)) => {
            use std::io::Read;
            ensure!(
                fs::symlink_metadata(&path)?.is_file(),
                "prompt must be a regular file"
            );
            let mut text = String::new();
            fs::File::open(path)?.take(4097).read_to_string(&mut text)?;
            text
        }
        _ => bail!("provide exactly one of --prompt or --prompt-file"),
    };
    let spec = ImageGenJobSpec {
        model_cid: args.model_sha256,
        prompt,
        width: args.width,
        height: args.height,
        steps: args.steps.unwrap_or(default_steps),
        seed: args.seed,
        sampler: sampler.to_string(),
        scheduler: scheduler.to_string(),
        max_duration_ms: args
            .timeout_secs
            .checked_mul(1000)
            .context("deadline overflow")?,
        components,
        reference_image_cid: args.reference_image_sha256,
        placement: None,
    };
    worker::validate_job(&spec)?;
    let job = ManifestBuilder::new(JobSpec::ImageGen(spec)).sign_with(&identity)?;
    if !args.runtime.rpc.is_empty() {
        ensure!(
            args.runtime
                .backend
                .as_ref()
                .is_some_and(|value| value.to_ascii_lowercase().contains("rpc")),
            "generation over RPC requires an explicit RPC device placement"
        );
    }
    let worker = ImageWorker {
        runtime: args.runtime.into(),
        pre_spawn_verify: None,
        model: args.model.canonicalize().context("resolve model path")?,
        components: paths,
        reference_image: args.reference_image,
        state_dir: state.clone(),
        identity: identity.clone(),
    };
    let (handle, mut stream) = worker.execute(job.clone()).await?;
    let mut artifact = None;
    let mut cancelled = false;
    let (eof_tx, mut eof_rx) = tokio::sync::oneshot::channel();
    if args.cancel_on_stdin_eof {
        std::thread::spawn(move || {
            use std::io::Read;
            let _ = std::io::copy(
                &mut std::io::stdin().lock().take(u64::MAX),
                &mut std::io::sink(),
            );
            let _ = eof_tx.send(());
        });
    }

    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let (result, error) = loop {
        let event = tokio::select! {
            event = stream.next() => event,
            _ = &mut eof_rx, if args.cancel_on_stdin_eof && !cancelled => {
                cancelled = true;
                handle.cancel();
                continue;
            }
            _ = &mut signal, if !cancelled => {
                cancelled = true;
                handle.cancel();
                continue;
            }
        };
        match event.context("worker ended without a terminal event")? {
            JobEvent::Progress(progress) => {
                if args.events {
                    println!(
                        "{}",
                        serde_json::json!({"type":"progress","fraction":progress.fraction,"message":progress.message})
                    );
                } else if let Some(message) = progress.message {
                    eprintln!("{message}");
                }
            }
            JobEvent::Output(chunk) => {
                ensure!(
                    artifact.is_none() && chunk.seq == 0 && chunk.kind == "image_artifact",
                    "unexpected output event"
                );
                artifact = Some(serde_json::from_slice::<ImageArtifact>(&chunk.data)?);
            }
            JobEvent::Final { result, error } => break (result, error),
            _ => bail!("unsupported worker event"),
        }
    };
    let receipt = handle.finish().await?;
    ensure!(
        receipt.result == result,
        "terminal result differs from receipt"
    );
    receipt.verify()?;
    let run = tempfile::Builder::new().prefix("run-").tempdir_in(&state)?;
    fs::write(
        run.path().join("manifest.json"),
        serde_json::to_vec_pretty(&job)?,
    )?;
    fs::write(
        run.path().join("receipt.json"),
        serde_json::to_vec_pretty(&receipt)?,
    )?;
    ensure!(
        result.completion != Completion::Stop || artifact.is_some(),
        "successful worker result missing artifact"
    );
    if let Some(artifact) = artifact {
        let store = ArtifactStore::new(state.join("artifacts"))?;
        let id = BlobId::from_hex(&artifact.cid).context("invalid image CID")?;
        let source = store
            .get_blob_path(&id)
            .context("generated artifact missing")?;
        fs::copy(source, run.path().join("image.png"))?;
        fs::write(
            run.path().join("artifact.json"),
            serde_json::to_vec_pretty(&artifact)?,
        )?;
        if let JobSpec::ImageGen(spec) = &job.payload {
            if let Some(cid) = &spec.reference_image_cid {
                let id = BlobId::from_hex(cid).context("invalid reference CID")?;
                fs::copy(
                    store
                        .get_blob_path(&id)
                        .context("reference image missing")?,
                    run.path().join("reference.png"),
                )?;
            }
        }
        verify_run(run.path(), &identity)?;
    }
    let run_path = run.keep();
    if result.completion != Completion::Stop {
        bail!(
            "generation ended {:?}: {}; signed receipt saved in {}",
            result.completion,
            error.unwrap_or_default(),
            run_path.display()
        );
    }
    let mut value = serde_json::json!({
        "run": run_path,
        "image": run_path.join("image.png"),
        "duration_ms": result.metrics.total_duration_ms,
        "worker_pubkey": receipt.worker_pubkey,
        "job_id": receipt.job_id,
        "verified": true
    });
    if args.events {
        value["type"] = serde_json::json!("result");
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

fn verify_run(run: &Path, identity: &NodeIdentity) -> Result<ImageArtifact> {
    let manifest: SignedManifest<JobSpec> =
        serde_json::from_slice(&fs::read(run.join("manifest.json"))?)?;
    let receipt: SignedReceipt<JobResult> =
        serde_json::from_slice(&fs::read(run.join("receipt.json"))?)?;
    let artifact: ImageArtifact = serde_json::from_slice(&fs::read(run.join("artifact.json"))?)?;
    manifest.verify()?;
    receipt.verify()?;
    let trusted_key = hex::encode(identity.verifying_key().to_bytes());
    ensure!(
        manifest.signer_pubkey == trusted_key && receipt.worker_pubkey == trusted_key,
        "manifest or receipt signer differs from expected local identity"
    );
    let hash = manifest.manifest_hash()?;
    ensure!(
        receipt.job_id_bytes() == Some(hash) && receipt.result.job_spec_hash == hash,
        "receipt job binding mismatch"
    );
    ensure!(
        receipt.result.completion == Completion::Stop,
        "image job did not finish successfully"
    );
    let JobSpec::ImageGen(spec) = manifest.payload else {
        bail!("expected image job")
    };
    worker::validate_job(&spec)?;
    if let Some(cid) = &spec.reference_image_cid {
        worker::read_reference_png(&run.join("reference.png"), cid)?;
    }
    let (measured, _) = ImageArtifact::from_png(&run.join("image.png"), &spec)?;
    ensure!(measured == artifact, "image artifact mismatch");
    let mut accumulator = CommitmentAccumulator::new();
    accumulator.update(&artifact.chunk()?);
    let (commitment, count) = accumulator.finalize();
    ensure!(
        receipt.result.output_commitment == commitment
            && receipt.result.output_chunk_count == count,
        "image commitment mismatch"
    );
    Ok(artifact)
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Commands::Devices(args) => devices(args).await,
        Commands::Generate(args) => generate(*args).await,
        Commands::PeerId { state_dir } => {
            println!("{}", tunnel::peer_id(&tunnel::load_identity(&state_dir)?)?);
            Ok(())
        }
        Commands::RpcServe {
            state_dir,
            listen,
            allow_peer,
            target,
        } => {
            tunnel::validate_rpc_target(target)?;
            tunnel::serve(
                tunnel::load_identity(&state_dir)?,
                &listen,
                allow_peer,
                target,
            )
            .await
        }
        Commands::RpcForward {
            state_dir,
            peer,
            port,
        } => tunnel::forward(tunnel::load_identity(&state_dir)?, &peer, port).await,
        Commands::Verify { state_dir, run } => {
            let identity = NodeIdentity::load(&state_dir.join("identity.key"))?;
            let artifact = verify_run(&run, &identity)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "verified": true, "artifact": artifact
                }))?
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phase_protocol::JobMetrics;
    use phase_receipt::ReceiptBuilder;

    fn job_spec() -> ImageGenJobSpec {
        ImageGenJobSpec {
            model_cid: "a".repeat(64),
            prompt: "A still life".to_string(),
            width: 64,
            height: 64,
            steps: 4,
            seed: 42,
            sampler: "euler_a".to_string(),
            scheduler: "discrete".to_string(),
            max_duration_ms: 3000,
            components: None,
            reference_image_cid: None,
            placement: None,
        }
    }

    fn write_png(path: &Path, shade: u8) {
        let mut encoder = png::Encoder::new(fs::File::create(path).unwrap(), 64, 64);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![shade; 64 * 64 * 3]).unwrap();
    }

    #[test]
    fn image_job_bounds_and_wire_kind() {
        let mut spec = job_spec();
        assert!(worker::validate_job(&spec).is_ok());
        let serialized = serde_json::to_value(JobSpec::ImageGen(spec.clone())).unwrap();
        assert_eq!(serialized["kind"], "image_gen");
        assert!(serialized.get("components").is_none());
        assert!(serialized.get("reference_image_cid").is_none());
        assert!(serialized.get("placement").is_none());
        let decoded: JobSpec = serde_json::from_value(serialized).unwrap();
        assert!(matches!(decoded, JobSpec::ImageGen(spec) if spec.components.is_none()));
        spec.width = u32::MAX;
        assert!(worker::validate_job(&spec).is_err());
        spec.width = 64;
        spec.steps = 0;
        assert!(worker::validate_job(&spec).is_err());
    }

    #[test]
    fn modern_image_manifest_binds_components_and_fixed_schedule() {
        let mut spec = job_spec();
        spec.sampler = "euler".to_string();
        spec.scheduler = "model_default".to_string();
        spec.steps = 8;
        spec.components = Some(ImageGenComponents {
            profile: ImageGenProfile::QwenImage21Turbo,
            text_encoder_cid: "b".repeat(64),
            vae_cid: "c".repeat(64),
        });
        assert!(worker::validate_job(&spec).is_ok());
        let identity = NodeIdentity::generate();
        let mut job = ManifestBuilder::new(JobSpec::ImageGen(spec.clone()))
            .sign_with(&identity)
            .unwrap();
        job.verify().unwrap();
        if let JobSpec::ImageGen(ref mut edited) = job.payload {
            edited.components.as_mut().unwrap().vae_cid = "d".repeat(64);
        }
        assert!(job.verify().is_err());
        spec.steps = 7;
        assert!(worker::validate_job(&spec).is_err());
        spec.steps = 8;
        spec.components.as_mut().unwrap().text_encoder_cid = "bad".to_string();
        assert!(worker::validate_job(&spec).is_err());
    }

    #[test]
    fn reference_image_is_bound_to_manifest_and_verified_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let reference = temp.path().join("reference.png");
        write_png(&reference, 99);
        let cid = BlobId::from_content(&fs::read(&reference).unwrap()).to_string();
        let mut spec = job_spec();
        spec.reference_image_cid = Some(cid.clone());
        assert!(worker::validate_job(&spec).is_err());
        spec.sampler = "euler".into();
        spec.scheduler = "model_default".into();
        spec.components = Some(ImageGenComponents {
            profile: ImageGenProfile::Flux3Klein,
            text_encoder_cid: "b".repeat(64),
            vae_cid: "c".repeat(64),
        });
        assert!(worker::validate_job(&spec).is_ok());
        let mut signed = ManifestBuilder::new(JobSpec::ImageGen(spec.clone()))
            .sign_with(&NodeIdentity::generate())
            .unwrap();
        assert!(signed.verify().is_ok());
        assert!(worker::read_reference_png(&reference, &cid).is_ok());
        if let JobSpec::ImageGen(ref mut spec) = signed.payload {
            spec.reference_image_cid = None;
        }
        assert!(signed.verify().is_err());
        write_png(&reference, 42);
        assert!(worker::read_reference_png(&reference, &cid).is_err());
    }

    #[test]
    fn receipt_binds_image_bytes_and_expected_signer() {
        let identity = NodeIdentity::generate();
        let temp = tempfile::tempdir().unwrap();
        let run = temp.path();
        let spec = job_spec();
        write_png(&run.join("image.png"), 42);
        let (artifact, _) = ImageArtifact::from_png(&run.join("image.png"), &spec).unwrap();
        let job = ManifestBuilder::new(JobSpec::ImageGen(spec))
            .sign_with(&identity)
            .unwrap();
        let hash = job.manifest_hash().unwrap();
        let mut acc = CommitmentAccumulator::new();
        acc.update(&artifact.chunk().unwrap());
        let (output_commitment, output_chunk_count) = acc.finalize();
        let result = JobResult {
            job_spec_hash: hash,
            output_commitment,
            output_chunk_count,
            completion: Completion::Stop,
            resumption: None,
            metrics: JobMetrics::default(),
        };
        let receipt = ReceiptBuilder::new(result, hash)
            .sign_with(&identity)
            .unwrap();
        for (name, bytes) in [
            ("manifest.json", serde_json::to_vec(&job).unwrap()),
            ("receipt.json", serde_json::to_vec(&receipt).unwrap()),
            ("artifact.json", serde_json::to_vec(&artifact).unwrap()),
        ] {
            fs::write(run.join(name), bytes).unwrap();
        }
        assert_eq!(verify_run(run, &identity).unwrap(), artifact);
        assert!(verify_run(run, &NodeIdentity::generate()).is_err());
        write_png(&run.join("image.png"), 43);
        assert!(verify_run(run, &identity).is_err());
    }

    #[tokio::test]
    async fn image_worker_rejects_untrusted_signer_before_runtime_access() {
        let worker = ImageWorker {
            runtime: Runtime {
                executable: PathBuf::from("/unavailable/sd-cli"),
                sha256: "a".repeat(64),
                rpc: Vec::new(),
                backend: None,
                max_vram_gib: 8,
                diagnostics: false,
                placement: None,
            },
            pre_spawn_verify: None,
            model: PathBuf::from("/unavailable/checkpoint"),
            components: None,
            reference_image: None,
            state_dir: PathBuf::from("/unavailable/state"),
            identity: NodeIdentity::generate(),
        };
        let stranger = NodeIdentity::generate();
        let job = ManifestBuilder::new(JobSpec::ImageGen(job_spec()))
            .sign_with(&stranger)
            .unwrap();
        assert!(matches!(
            worker.execute(job).await,
            Err(phase_protocol::WorkerError::BadManifest(_))
        ));
    }

    #[test]
    fn pinned_model_digest_rejects_modified_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("model");
        fs::write(&file, b"original bytes").unwrap();
        let digest = BlobId::from_content(b"original bytes");
        assert!(worker::verify_file(&file, digest.as_str()).is_ok());
        fs::write(&file, b"modified bytes").unwrap();
        assert!(worker::verify_file(&file, digest.as_str()).is_err());
    }

    #[test]
    fn non_loopback_rpc_is_rejected() {
        let runtime = Runtime {
            executable: std::env::current_exe().unwrap(),
            sha256: "a".repeat(64),
            rpc: vec!["192.0.2.10:50052".parse().unwrap()],
            backend: None,
            max_vram_gib: 8,
            diagnostics: false,
            placement: None,
        };
        assert!(runtime
            .verify()
            .unwrap_err()
            .to_string()
            .contains("loopback"));
    }
}
