#![deny(unsafe_code)]

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use clap::{Parser, Subcommand};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::StreamExt;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, mpsc, Arc};
use std::time::Duration;
use tracing::{info, warn};

// Use the plasm library crate
use plasm::{
    config::Config,
    network::{
        Discovery, DiscoveryConfig, ExecutionHandler, JobRequest, JobRequirements, PeerCapabilities,
    },
    provider::ProviderServer,
    wasm::runtime::{Wasm3Runtime, MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, MAX_WASM_BYTES},
    worker::{WasmtimeWorker, WorkerSecurityConfig},
};

// Persistent Ed25519 node identity (phase-identity crate, M3 of phase-core).
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};
use phase_artifact_server::{ArtifactStore, BlobId};
use phase_identity::{default_identity_path, NodeIdentity};
use phase_manifest::ManifestBuilder;
use phase_protocol::{
    CommitmentAccumulator, Completion, JobEvent, JobResult, JobSpec, OutputChunk, SignedReceipt,
    WasmJobSpec, Worker,
};

#[derive(Parser)]
#[command(name = "plasmd")]
#[command(about = "Phase local WASM execution daemon", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a default config file
    Init {
        /// Where to create the config file (default: ~/.config/plasm/config.json)
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Start the daemon
    Start {
        /// Configuration file path (default: auto-detect from ~/.config/plasm/ or /etc/plasm/)
        #[arg(short, long)]
        config: Option<String>,

        /// Listen addresses (overrides config file, can be specified multiple times)
        /// Format: /ip4/0.0.0.0/tcp/8000 or /ip4/192.168.1.144/tcp/8000
        #[arg(short, long)]
        listen: Vec<String>,

        /// Peer multiaddrs to connect to (overrides config file, can be specified multiple times)
        /// Format: /ip4/192.168.1.25/tcp/12345/p2p/12D3Koo...
        /// Or: /ip4/192.168.1.25/tcp/12345 (peer ID will be discovered)
        #[arg(short, long)]
        peer: Vec<String>,
    },
    /// Execute a WASM module locally (for testing)
    ///
    /// Redirected stdin must reach EOF within 5 seconds or execution is refused.
    /// Interactive stdin is empty.
    Run {
        /// Path to WASM file
        wasm_file: String,

        /// Arguments to pass to WASM module
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,

        /// Quiet mode: suppress logs, output only WASM stdout
        #[arg(short, long)]
        quiet: bool,
    },
    /// Execute a job from JSON request (for testing M3 signing)
    ExecuteJob {
        /// Path to WASM file
        wasm_file: String,

        /// Arguments to pass to WASM module
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Execute one explicitly selected local WASM module as a signed compute job
    ///
    /// Redirected stdin becomes the signed job's bounded input and must reach EOF within
    /// 5 seconds or execution is refused. Interactive stdin is empty.
    /// Writes JSON with the verified signed receipt and exact ordered output chunks.
    Compute {
        /// Existing local WASM module file (only its exact CID is approved)
        wasm_file: PathBuf,

        /// Existing local artifact directory; no artifacts are fetched remotely
        #[arg(short = 'a', long)]
        artifacts: PathBuf,

        /// Existing node identity file (otherwise an invocation-local signer is generated)
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Start boot artifact provider server
    Serve {
        /// Artifacts directory
        #[arg(short = 'a', long)]
        artifacts: Option<PathBuf>,

        /// Release channel
        #[arg(short = 'c', long, default_value = "stable")]
        channel: String,

        /// Architecture (auto-detect if not specified)
        #[arg(short = 'A', long)]
        arch: Option<String>,

        /// HTTP port
        #[arg(short = 'p', long, default_value = "8080")]
        port: u16,

        /// Bind address
        #[arg(short = 'b', long, default_value = "0.0.0.0")]
        bind: String,

        /// Disable DHT advertisement
        #[arg(long)]
        no_dht: bool,

        /// Disable mDNS (DNS-SD) advertisement
        #[arg(long)]
        no_mdns: bool,

        /// Manifest URL to publish in the DHT record, such as a signed boot manifest.
        /// Default: http://<bind>:<port>/<channel>/<arch>/manifest.json, which needs a
        /// --bind address peers can reach (not 0.0.0.0 or ::)
        #[arg(long, value_name = "URL", conflicts_with = "no_dht")]
        manifest_url: Option<String>,

        /// Raw 32-byte Ed25519 seed for the nonce-bound /v1/time endpoint.
        #[arg(long, value_name = "PATH")]
        time_signing_key: Option<PathBuf>,

        /// Raw 32-byte Ed25519 seed for signing manifest pointers.
        #[arg(long, value_name = "PATH", conflicts_with = "no_dht")]
        dht_signing_key: Option<PathBuf>,

        /// Minimum release generation advertised in the signed pointer.
        #[arg(long, requires = "dht_signing_key", alias = "min-generation")]
        dht_min_generation: Option<u64>,

        /// Optional sha256:<64 hex> digest of the advertised static manifest.
        #[arg(long, requires = "dht_signing_key")]
        dht_manifest_sha256: Option<String>,

        /// libp2p listen multiaddr for the DHT node [default: /ip4/<bind>/tcp/0]
        #[arg(long, value_name = "MULTIADDR", conflicts_with = "no_dht")]
        dht_listen: Option<String>,

        /// DHT peer to join, /ip4|ip6/<addr>/tcp/<port>/p2p/<peer-id>. Repeatable
        #[arg(long, value_name = "MULTIADDR", conflicts_with = "no_dht")]
        dht_bootstrap: Vec<String>,

        /// Once the record is published, write the DHT node's dialable multiaddrs
        /// (for phase-discover --bootstrap) to this file, one per line
        #[arg(long, value_name = "PATH", conflicts_with = "no_dht")]
        dht_addr_file: Option<PathBuf>,

        /// DHT node identity file, created if missing, for a stable peer ID
        /// [default: a new identity each run]
        #[arg(long, value_name = "PATH", conflicts_with = "no_dht")]
        dht_identity: Option<PathBuf>,
    },
    /// Provider management commands
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },
    /// Trusted Circle WASM sharing with explicitly enrolled peers
    ///
    /// Off by default. A node serves only after its operator grants exact peer
    /// keys and module CIDs and turns sharing on; submitting work never enables
    /// serving. Modules are never uploaded or fetched: a peer names a content ID
    /// that the serving operator imported and approved locally.
    Circle {
        #[command(subcommand)]
        command: CircleCommands,
    },
    /// Show version information
    Version,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ShareState {
    On,
    Off,
}

#[derive(Subcommand)]
enum CircleCommands {
    /// Create the identity file if missing and print its public key and PeerId
    Id {
        /// Node identity file (32-byte secret, created owner-private)
        #[arg(long)]
        identity: PathBuf,
    },
    /// Write the built-in deterministic lab modules and print their CIDs
    Fixtures {
        /// Output directory for sum.wasm, echo.wasm and spin.wasm
        #[arg(long)]
        out: PathBuf,
    },
    /// Add exact grants: circle peer keys and locally imported module CIDs
    Grant {
        /// Owner-private PLASM config file (created if missing)
        #[arg(long)]
        config: PathBuf,
        /// This node's own identity, authorized as its local submitter
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Local artifact store that approved modules are imported into
        #[arg(short = 'a', long)]
        artifacts: Option<PathBuf>,
        /// Lowercase hex Ed25519 key of a Trusted Circle peer (repeatable)
        #[arg(long = "submitter")]
        submitters: Vec<String>,
        /// Local WASM file to import and approve by exact CID (repeatable)
        #[arg(long = "module")]
        modules: Vec<PathBuf>,
    },
    /// Withdraw circle peer grants or module approvals
    Revoke {
        /// Owner-private PLASM config file
        #[arg(long)]
        config: PathBuf,
        /// Circle peer key to withdraw (repeatable)
        #[arg(long = "submitter")]
        submitters: Vec<String>,
        /// Module CID to withdraw (repeatable)
        #[arg(long = "module-cid")]
        module_cids: Vec<String>,
    },
    /// Turn Trusted Circle sharing on or off; a running `circle serve` applies it live
    Share {
        /// Owner-private PLASM config file
        #[arg(long)]
        config: PathBuf,
        #[arg(value_enum)]
        state: ShareState,
    },
    /// Serve approved modules to enrolled peers until interrupted
    ///
    /// Prints one JSON line with this node's PeerId and listen addresses, then
    /// re-reads the config every 250 ms. An unreadable or invalid config turns
    /// sharing off and cancels in-flight jobs until it is fixed. Logs carry
    /// counts only unless RUST_LOG opts into transport logs (PeerIds, addresses).
    /// Refuses to start in Phase Boot Private mode or on TailsOS.
    Serve {
        /// Owner-private PLASM config file
        #[arg(long)]
        config: PathBuf,
        /// Local artifact store holding the approved modules
        #[arg(short = 'a', long)]
        artifacts: PathBuf,
        /// This node's identity file
        #[arg(long)]
        identity: PathBuf,
        /// Listen multiaddr (repeatable)
        #[arg(long = "listen", default_value = "/ip4/0.0.0.0/tcp/0")]
        listen: Vec<String>,
    },
    /// Submit one job to a Trusted Circle peer and print its verified result
    ///
    /// Redirected stdin is the job input (EOF within 5 seconds). Prints JSON.
    /// Exit status: 0 verified success, 2 refused, 3 failed by the worker
    /// (for example revoked), 4 verified but not successful (cancelled or a
    /// limit), 5 local parity mismatch, 1 any other error.
    Submit {
        /// Peer multiaddr ending in /p2p/<peer-id>
        #[arg(long)]
        peer: String,
        /// This node's identity file; the peer must have granted its key
        #[arg(long)]
        identity: PathBuf,
        /// Exact module CID approved on the peer
        #[arg(long)]
        module_cid: String,
        #[arg(long, default_value_t = 30_000)]
        max_duration_ms: u64,
        #[arg(long, default_value_t = 64 * 1024 * 1024)]
        max_memory_bytes: u64,
        /// Cancel the job after this many milliseconds
        #[arg(long)]
        cancel_after_ms: Option<u64>,
        /// Local copy of the module: run it locally and compare output commitments
        #[arg(long)]
        parity: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ProviderCommands {
    /// Show provider status
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Provider HTTP address
        #[arg(short, long, default_value = "http://localhost:8080")]
        addr: String,
    },
    /// List available artifacts
    List {
        /// Provider HTTP address
        #[arg(short, long, default_value = "http://localhost:8080")]
        addr: String,
    },
}

/// Bound local file and redirected stdin reads before allocating guest memory.
fn read_bounded(reader: impl Read, max: usize, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(max as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= max, "{label} exceeds {max} bytes");
    Ok(bytes)
}

const CLI_STDIN_DEADLINE: Duration = Duration::from_secs(5);

/// Local one-shot CLI only. A pipe might never reach EOF, even after delivering
/// some bytes. Keep the read on a dedicated std thread, not Tokio's blocking
/// pool: shutdown must not wait for an uninterruptible stdin read. On timeout
/// the command returns an error before executing any guest, and process exit
/// terminates the detached reader.
fn read_stdin_with_deadline(
    reader: impl Read + Send + 'static,
    max: usize,
    deadline: Duration,
) -> Result<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let _reader = std::thread::Builder::new()
        .name("plasm-cli-stdin".into())
        .spawn(move || {
            let _ = tx.send(read_bounded(reader, max, "WASM stdin"));
        })
        .context("start local stdin reader")?;
    match rx.recv_timeout(deadline) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => anyhow::bail!(
            "WASM stdin read timed out after {} seconds; close the input pipe",
            deadline.as_secs_f64()
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("WASM stdin reader stopped"),
    }
}

fn read_cli_stdin() -> Result<Vec<u8>> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(Vec::new());
    }
    read_stdin_with_deadline(stdin, MAX_INPUT_BYTES, CLI_STDIN_DEADLINE)
}

/// Select and import only the bounded bytes read from the operator's file.
fn import_local_module(wasm_file: &Path, artifacts: &ArtifactStore) -> Result<BlobId> {
    let metadata = std::fs::metadata(wasm_file).context("inspect local WASM module")?;
    anyhow::ensure!(metadata.is_file(), "WASM module must be a regular file");
    anyhow::ensure!(
        metadata.len() <= MAX_WASM_BYTES as u64,
        "WASM module exceeds size limit"
    );
    let file = std::fs::File::open(wasm_file).context("open local WASM module")?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "WASM module must be a regular file"
    );
    let module = read_bounded(file, MAX_WASM_BYTES, "WASM module")?;
    let cid = BlobId::from_content(&module);
    // Refuse pre-existing symlinked store subdirectories: the explicit store
    // selection does not grant permission to import into another directory.
    let blobs = artifacts.base_dir().join("blobs");
    for directory in [
        blobs.clone(),
        blobs.join(cid.prefix()),
        blobs.join(".staging"),
        blobs.join(".staging").join(cid.prefix()),
    ] {
        match std::fs::symlink_metadata(&directory) {
            Ok(meta) => anyhow::ensure!(
                meta.is_dir(),
                "artifact store contains a non-directory or symlink"
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    artifacts.install_blob(&module[..], &cid, module.len() as u64)?;
    Ok(cid)
}

#[derive(Debug, serde::Serialize)]
struct LocalComputeReport {
    module_cid: String,
    manifest_hash: String,
    outputs: Vec<OutputChunk>,
    receipt: SignedReceipt<JobResult>,
}

/// Verify provenance, exact terminal result and ordered output transcript
/// before returning anything to the CLI's output writer.
fn verify_local_compute(
    receipt: &SignedReceipt<JobResult>,
    result: &JobResult,
    outputs: &[OutputChunk],
    manifest_hash: [u8; 32],
    worker_pubkey: &str,
) -> Result<()> {
    receipt
        .verify()
        .context("compute receipt signature verification failed")?;
    anyhow::ensure!(
        receipt.worker_pubkey == worker_pubkey,
        "unexpected compute receipt signer"
    );
    anyhow::ensure!(
        receipt.job_id_bytes() == Some(manifest_hash) && result.job_spec_hash == manifest_hash,
        "compute receipt manifest hash mismatch"
    );
    anyhow::ensure!(
        &receipt.result == result,
        "compute receipt terminal result mismatch"
    );
    anyhow::ensure!(
        result.completion == Completion::Stop,
        "local compute did not complete successfully: {:?}",
        result.completion
    );
    let mut commitment = CommitmentAccumulator::new();
    // The batch worker emits exactly one stdout and one stderr chunk, even when empty.
    anyhow::ensure!(outputs.len() == 2, "incomplete compute output transcript");
    for (seq, (chunk, kind)) in outputs.iter().zip(["stdout", "stderr"]).enumerate() {
        anyhow::ensure!(
            chunk.seq == seq as u64 && chunk.kind == kind,
            "unexpected compute output order or kind"
        );
        anyhow::ensure!(
            chunk.data.len() <= MAX_OUTPUT_BYTES,
            "compute output exceeds size limit"
        );
        commitment.update(chunk);
    }
    anyhow::ensure!(
        commitment.finalize() == (result.output_commitment, result.output_chunk_count),
        "compute output commitment mismatch"
    );
    Ok(())
}

fn local_compute_identity(path: Option<&Path>) -> Result<NodeIdentity> {
    let Some(path) = path else {
        return Ok(NodeIdentity::generate());
    };
    // NodeIdentity's existing on-disk format is a raw 32-byte secret.
    // Reject special files and unrelated files before handing off to its loader.
    let metadata = std::fs::metadata(path).context("inspect local signing identity")?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() == 32,
        "local signing identity must be a 32-byte regular file"
    );
    Ok(NodeIdentity::load(path)?)
}

async fn local_compute(
    wasm_file: &Path,
    artifacts: &Path,
    input: Vec<u8>,
    identity: NodeIdentity,
) -> Result<LocalComputeReport> {
    anyhow::ensure!(
        input.len() <= MAX_INPUT_BYTES,
        "WASM stdin exceeds size limit"
    );
    anyhow::ensure!(artifacts.is_dir(), "artifact directory must already exist");
    let store = Arc::new(ArtifactStore::new(artifacts.canonicalize()?)?);
    let cid = import_local_module(wasm_file, &store)?;
    let worker_pubkey = hex::encode(identity.verifying_key().to_bytes());
    let job = ManifestBuilder::new(JobSpec::Wasm(WasmJobSpec {
        module_cid: cid.to_string(),
        input,
        max_duration_ms: None,
        max_memory_bytes: None,
    }))
    .sign_with(&identity)?;
    job.verify()?;
    let manifest_hash = job.manifest_hash()?;
    let worker = WasmtimeWorker::new(identity)
        .with_artifact_store(store)
        .with_security(WorkerSecurityConfig {
            approved_module_cids: vec![cid.clone()],
            authorized_submitters: vec![worker_pubkey.clone()],
            ..WorkerSecurityConfig::default()
        });
    let (handle, mut stream) = worker.execute(job).await?;
    anyhow::ensure!(
        handle.job_id().0 == manifest_hash,
        "compute handle manifest hash mismatch"
    );
    let mut outputs = Vec::with_capacity(2);
    let (result, error) = loop {
        match stream
            .next()
            .await
            .context("compute stream ended before final result")?
        {
            JobEvent::Output(chunk) => {
                anyhow::ensure!(
                    outputs.len() < 2 && chunk.data.len() <= MAX_OUTPUT_BYTES,
                    "compute output exceeds limits"
                );
                outputs.push(chunk);
            }
            JobEvent::Final { result, error } => break (result, error),
            JobEvent::Progress(_) => {}
            _ => anyhow::bail!("unexpected compute stream event"),
        }
    };
    anyhow::ensure!(
        stream.next().await.is_none(),
        "compute stream continued after final result"
    );
    let receipt = handle.finish().await?;
    verify_local_compute(&receipt, &result, &outputs, manifest_hash, &worker_pubkey)?;
    anyhow::ensure!(
        error.is_none(),
        "unexpected error in completed compute result"
    );
    Ok(LocalComputeReport {
        module_cid: cid.to_string(),
        manifest_hash: hex::encode(manifest_hash),
        outputs,
        receipt,
    })
}

// ---------------------------------------------------------------------------
// Trusted Circle CLI
// ---------------------------------------------------------------------------

const CIRCLE_CONFIG_POLL: Duration = Duration::from_millis(250);
const CIRCLE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn load_or_default_config(path: &Path) -> Result<Config> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Config::load(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error.into()),
    }
}

/// The artifact store a circle node serves from must be a real directory
/// (not a symlink) that only its owner can read or change. Owner-privacy is
/// verified with Unix permission bits only, so elsewhere this refuses, as
/// serving does.
fn ensure_private_store_dir(path: &Path) -> Result<()> {
    plasm::network::circle::sharing_platform_supported().map_err(anyhow::Error::msg)?;
    let metadata = std::fs::symlink_metadata(path).context("inspect artifact directory")?;
    anyhow::ensure!(
        metadata.is_dir(),
        "artifact store must be a directory, not a symlink"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "artifact store must be owner-private (chmod 700)"
        );
    }
    Ok(())
}

/// Open (creating owner-private if missing) the operator's artifact store.
fn open_private_store(path: &Path) -> Result<ArtifactStore> {
    if !path.exists() {
        std::fs::create_dir_all(path).context("create artifact directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    ensure_private_store_dir(path)?;
    ArtifactStore::new(path.canonicalize()?)
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn circle_config_summary(config: &Config) -> serde_json::Value {
    serde_json::json!({
        "share_wasm": config.share_wasm && config.provide_wasm_enabled,
        "circle_submitters": config.circle_submitters.len(),
        "approved_module_cids": config.approved_module_cids,
    })
}

fn circle_grant(
    config_path: &Path,
    identity: Option<&Path>,
    artifacts: Option<&Path>,
    submitters: Vec<String>,
    modules: &[PathBuf],
) -> Result<()> {
    let mut config = load_or_default_config(config_path)?;
    if let Some(identity) = identity {
        let identity = local_compute_identity(Some(identity))?;
        let key = hex::encode(identity.verifying_key().to_bytes());
        push_unique(&mut config.authorized_submitters, key);
    }
    for key in submitters {
        push_unique(&mut config.circle_submitters, key);
    }
    if !modules.is_empty() {
        let artifacts = artifacts.context("--artifacts is required to approve modules")?;
        let store = open_private_store(artifacts)?;
        for module in modules {
            let cid = import_local_module(module, &store)?;
            push_unique(&mut config.approved_module_cids, cid.to_string());
        }
    }
    config.save(config_path)?;
    print_json(&circle_config_summary(&config))
}

fn circle_revoke(config_path: &Path, submitters: &[String], module_cids: &[String]) -> Result<()> {
    let mut config = Config::load(config_path)?;
    config.circle_submitters.retain(|key| {
        !submitters
            .iter()
            .any(|revoked| revoked.eq_ignore_ascii_case(key))
    });
    config.approved_module_cids.retain(|cid| {
        !module_cids
            .iter()
            .any(|revoked| revoked.eq_ignore_ascii_case(cid))
    });
    // Withdrawing the last grant turns the matching switch off rather than
    // leaving a config that cannot be saved.
    if config.approved_module_cids.is_empty() {
        config.provide_wasm_enabled = false;
    }
    if config.circle_submitters.is_empty() || !config.provide_wasm_enabled {
        config.share_wasm = false;
    }
    config.save(config_path)?;
    print_json(&circle_config_summary(&config))
}

fn circle_share(config_path: &Path, state: ShareState) -> Result<()> {
    let mut config = Config::load(config_path)?;
    match state {
        ShareState::On => {
            config.provide_wasm_enabled = true;
            config.share_wasm = true;
            config
                .validate()
                .context("sharing needs a local identity, circle peers and approved modules (see `plasmd circle grant`)")?;
        }
        ShareState::Off => config.share_wasm = false,
    }
    config.save(config_path)?;
    print_json(&circle_config_summary(&config))
}

async fn circle_serve(
    config_path: &Path,
    artifacts: &Path,
    identity: &Path,
    listen: &[String],
) -> Result<()> {
    use plasm::network::circle::{
        privacy_mode_detected, sharing_platform_supported, CircleWasmGrants, CircleWasmServer,
        PRIVACY_MODE_REASON,
    };

    // Refuse before listening on anything.
    sharing_platform_supported().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(!privacy_mode_detected(), "{PRIVACY_MODE_REASON}");
    let identity = local_compute_identity(Some(identity))?;
    let config = Config::load(config_path)?;
    let grants = CircleWasmGrants::new(config.circle_wasm_policy()?);
    ensure_private_store_dir(artifacts)?;
    let store = Arc::new(ArtifactStore::new(artifacts.canonicalize()?)?);
    let worker = WasmtimeWorker::new(identity.clone())
        .with_capacity_hint(config.max_concurrent_jobs)
        .with_artifact_store(store);
    let server = Arc::new(CircleWasmServer::new(worker, grants.clone()));

    let discovery = Discovery::new(DiscoveryConfig {
        listen_addr: listen.first().cloned().unwrap_or_default(),
        identity: Some(identity.clone()),
        ..DiscoveryConfig::default()
    })?;
    for address in listen {
        discovery.listen(address).await?;
    }
    server.install(&discovery).await?;
    let mut listening = Vec::new();
    for _ in 0..100 {
        listening = discovery.listen_addrs().await?;
        if !listening.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    print_json(&serde_json::json!({
        "peer_id": discovery.local_peer_id().to_string(),
        "pubkey": discovery.public_key_hex(),
        "listen": listening.iter().map(ToString::to_string).collect::<Vec<_>>(),
    }))?;
    info!(
        sharing = grants.snapshot().share_wasm,
        "Trusted Circle WASM server ready"
    );

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut poll = tokio::time::interval(CIRCLE_CONFIG_POLL);
    let mut config_valid = true;
    let mut last_activity = server.activity();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = poll.tick() => {
                let changed = match grants.reload_from(config_path) {
                    Ok(changed) => {
                        config_valid = true;
                        changed
                    }
                    Err(error) => {
                        if config_valid {
                            warn!("circle config unusable, sharing off until fixed: {error:#}");
                        }
                        config_valid = false;
                        false
                    }
                };
                if changed {
                    let policy = grants.snapshot();
                    info!(
                        sharing = policy.share_wasm,
                        circle_submitters = policy.submitters.len(),
                        approved_modules = policy.approved_module_cids.len(),
                        "Trusted Circle grants reloaded"
                    );
                }
                let activity = server.activity();
                if activity != last_activity {
                    info!(activity = %serde_json::to_string(&activity)?, "Trusted Circle activity");
                    last_activity = activity;
                }
            }
        }
    }
    discovery.set_job_relay_stream_handler(None)?;
    Ok(())
}

#[derive(serde::Serialize)]
struct CircleParity {
    local_output_commitment: String,
    matches: bool,
}

#[derive(serde::Serialize)]
struct CircleSubmitOutput {
    status: &'static str,
    outcome: &'static str,
    job_id: String,
    module_cid: String,
    worker_pubkey: String,
    output_commitment: String,
    stdout: Option<String>,
    stderr: Option<String>,
    parity: Option<CircleParity>,
    receipt: SignedReceipt<JobResult>,
}

/// Run the operator's local copy of the module on a throwaway local worker
/// and return its verified output commitment.
async fn circle_local_parity(
    wasm_file: &Path,
    module_cid: &BlobId,
    input: Vec<u8>,
) -> Result<[u8; 32]> {
    let scratch = std::env::temp_dir().join(format!("plasmd-parity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&scratch).context("create parity scratch store")?;
    let result = local_compute(wasm_file, &scratch, input, NodeIdentity::generate()).await;
    let _ = std::fs::remove_dir_all(&scratch);
    let report = result?;
    anyhow::ensure!(
        report.module_cid == module_cid.as_str(),
        "parity module does not match the requested module CID"
    );
    Ok(report.receipt.result.output_commitment)
}

async fn wait_for_connection(discovery: &Discovery, peer: &PeerId) -> Result<()> {
    let deadline = tokio::time::Instant::now() + CIRCLE_CONNECT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        let snapshot = discovery.reachability_snapshot().await?;
        if snapshot.connections.iter().any(|c| &c.peer_id == peer) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("could not connect to the circle peer")
}

#[allow(clippy::too_many_arguments)]
async fn circle_submit(
    peer: &str,
    identity: &Path,
    module_cid: &str,
    max_duration_ms: u64,
    max_memory_bytes: u64,
    cancel_after_ms: Option<u64>,
    parity: Option<&Path>,
) -> Result<i32> {
    use plasm::network::circle::{
        privacy_mode_detected, submit_circle_wasm, CircleWasmError, CircleWasmRequest,
    };

    // This requester dials over clearnet; never from a Tor or private host.
    anyhow::ensure!(
        !privacy_mode_detected(),
        "Trusted Circle requests are disabled in Tor / privacy mode"
    );
    let input = read_cli_stdin()?;
    let identity = local_compute_identity(Some(identity))?;
    let module_cid = BlobId::from_hex(module_cid)
        .context("module CID must be a lowercase 64-character hex SHA-256")?;
    let address: Multiaddr = peer.parse().context("invalid peer multiaddr")?;
    let Some(Protocol::P2p(peer_id)) = address.iter().last() else {
        anyhow::bail!("peer multiaddr must end in /p2p/<peer-id>");
    };
    let mut request = CircleWasmRequest::new(module_cid.clone(), input.clone());
    request.max_duration = Duration::from_millis(max_duration_ms);
    request.max_memory_bytes = max_memory_bytes;

    // A requester installs no relay handler: consuming never serves.
    let discovery = Discovery::new(DiscoveryConfig {
        identity: Some(identity.clone()),
        ..DiscoveryConfig::default()
    })?;
    discovery.dial_peer(peer).await?;
    wait_for_connection(&discovery, &peer_id).await?;
    let cancel = async move {
        match cancel_after_ms {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            None => std::future::pending().await,
        }
    };
    let report = match submit_circle_wasm(&discovery, peer_id, &identity, &request, cancel).await {
        Ok(report) => report,
        Err(CircleWasmError::Refused(reason)) => {
            print_json(&serde_json::json!({ "status": "refused", "reason": reason }))?;
            return Ok(2);
        }
        Err(CircleWasmError::Failed(reason)) => {
            print_json(&serde_json::json!({ "status": "failed", "reason": reason }))?;
            return Ok(3);
        }
        Err(error) => return Err(error.into()),
    };

    let parity = match parity {
        Some(wasm_file) if report.is_success() => {
            let local = circle_local_parity(wasm_file, &module_cid, input).await?;
            Some(CircleParity {
                local_output_commitment: hex::encode(local),
                matches: local == report.output_commitment(),
            })
        }
        _ => None,
    };
    let code = match (&parity, report.is_success()) {
        (Some(parity), _) if !parity.matches => 5,
        (_, true) => 0,
        (_, false) => 4,
    };
    let text = |bytes: &Option<Vec<u8>>| {
        bytes
            .as_deref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    print_json(&CircleSubmitOutput {
        status: "verified",
        outcome: report.outcome_label(),
        job_id: hex::encode(report.job_id),
        module_cid: report.module_cid.to_string(),
        worker_pubkey: report.receipt.worker_pubkey.clone(),
        output_commitment: hex::encode(report.output_commitment()),
        stdout: text(&report.stdout),
        stderr: text(&report.stderr),
        parity,
        receipt: report.receipt.clone(),
    })?;
    Ok(code)
}

fn circle_fixtures(out: &Path) -> Result<()> {
    use plasm::network::circle::fixtures;

    std::fs::create_dir_all(out).context("create fixture directory")?;
    let mut written = serde_json::Map::new();
    for (name, source) in fixtures::ALL {
        let module = fixtures::assemble(source)?;
        let path = out.join(format!("{name}.wasm"));
        std::fs::write(&path, &module)?;
        written.insert(
            name.to_string(),
            serde_json::json!({
                "path": path.display().to_string(),
                "cid": BlobId::from_content(&module).to_string(),
            }),
        );
    }
    print_json(&written)
}

fn circle_id(path: &Path) -> Result<()> {
    let identity = NodeIdentity::load_or_create(path)?;
    let peer_id =
        plasm::network::circle::peer_id_of(&identity).context("identity has no PeerId")?;
    print_json(&serde_json::json!({
        "pubkey": hex::encode(identity.verifying_key().to_bytes()),
        "peer_id": peer_id.to_string(),
    }))
}

async fn run_circle(command: CircleCommands) -> Result<()> {
    match command {
        CircleCommands::Id { identity } => circle_id(&identity),
        CircleCommands::Fixtures { out } => circle_fixtures(&out),
        CircleCommands::Grant {
            config,
            identity,
            artifacts,
            submitters,
            modules,
        } => circle_grant(
            &config,
            identity.as_deref(),
            artifacts.as_deref(),
            submitters,
            &modules,
        ),
        CircleCommands::Revoke {
            config,
            submitters,
            module_cids,
        } => circle_revoke(&config, &submitters, &module_cids),
        CircleCommands::Share { config, state } => circle_share(&config, state),
        CircleCommands::Serve {
            config,
            artifacts,
            identity,
            listen,
        } => circle_serve(&config, &artifacts, &identity, &listen).await,
        CircleCommands::Submit {
            peer,
            identity,
            module_cid,
            max_duration_ms,
            max_memory_bytes,
            cancel_after_ms,
            parity,
        } => {
            let code = circle_submit(
                &peer,
                &identity,
                &module_cid,
                max_duration_ms,
                max_memory_bytes,
                cancel_after_ms,
                parity.as_deref(),
            )
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

/// What `plasmd serve` advertises on the Kademlia DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServeDhtPlan {
    /// `--no-dht`.
    Disabled,
    /// There is no truthful record to publish (for example the HTTP bind is
    /// 0.0.0.0 or port 0, or the channel cannot be a DHT key). HTTP still
    /// serves; the reason is shown to the operator.
    NotPublished(String),
    /// Publish a `ManifestRecord` pointing at `manifest_url`.
    Publish {
        manifest_url: String,
        http_addr: String,
    },
}

/// Decide what `plasmd serve` publishes. `--manifest-url` wins; otherwise the
/// provider's own `/<channel>/<arch>/manifest.json` route is advertised when
/// the bind address names a reachable host and the port is fixed. Only an
/// invalid explicit `--manifest-url` is an error: the HTTP provider must keep
/// starting for every invocation that worked before DHT publishing existed.
fn plan_serve_dht(
    no_dht: bool,
    manifest_url: Option<&str>,
    bind: &str,
    port: u16,
    channel: &str,
    arch: &str,
) -> Result<ServeDhtPlan> {
    if no_dht {
        return Ok(ServeDhtPlan::Disabled);
    }
    if let Err(error) = phase_artifact_server::validate_dht_label("channel", channel)
        .and_then(|()| phase_artifact_server::validate_dht_label("arch", arch))
    {
        return Ok(ServeDhtPlan::NotPublished(format!("{error:#}")));
    }
    if let Some(url) = manifest_url {
        return publishable_manifest_url(url);
    }
    if port == 0 {
        return Ok(ServeDhtPlan::NotPublished(
            "HTTP --port 0 is chosen at bind time, so there is no manifest URL to advertise; \
             pass --manifest-url <URL> or a fixed --port"
                .to_string(),
        ));
    }
    let host = match bind.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_unspecified() => {
            return Ok(ServeDhtPlan::NotPublished(format!(
                "HTTP bind {bind} gives peers no address to reach; \
                 pass --manifest-url <URL> or --bind <host>"
            )));
        }
        Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
        Ok(ip) => ip.to_string(),
        Err(_) => bind.to_string(),
    };
    let raw = format!("http://{host}:{port}/{channel}/{arch}/manifest.json");
    Ok(publishable_manifest_url(&raw).unwrap_or_else(|error| {
        ServeDhtPlan::NotPublished(format!("default manifest URL is not usable: {error:#}"))
    }))
}

/// Check a URL a provider may publish: http(s), a reachable host, no
/// credentials or fragment, and short enough for discovery clients.
fn publishable_manifest_url(raw: &str) -> Result<ServeDhtPlan> {
    let url = reqwest::Url::parse(raw).context("invalid manifest URL")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "manifest URL must be http:// or https://"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "manifest URL must not carry credentials"
    );
    anyhow::ensure!(
        url.fragment().is_none(),
        "manifest URL must not have a fragment"
    );
    let host = url.host_str().context("manifest URL has no host")?;
    anyhow::ensure!(
        !host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified()),
        "manifest URL host {host} is not an address peers can reach"
    );
    let http_port = url
        .port_or_known_default()
        .context("manifest URL has no port")?;
    anyhow::ensure!(http_port != 0, "manifest URL port must not be 0");
    let http_addr = format!("{host}:{http_port}");
    let manifest_url = url.to_string();
    anyhow::ensure!(
        manifest_url.len() <= phase_artifact_server::dht::MAX_MANIFEST_URL_BYTES,
        "manifest URL is longer than {} bytes",
        phase_artifact_server::dht::MAX_MANIFEST_URL_BYTES
    );
    Ok(ServeDhtPlan::Publish {
        manifest_url,
        http_addr,
    })
}

/// An operator who asked for DHT publishing (`--manifest-url` or any
/// `--dht-*` flag) gets an error instead of a provider that silently
/// publishes nothing, so a script waiting on `--dht-addr-file` cannot hang.
fn require_requested_dht(plan: &ServeDhtPlan, requested: bool) -> Result<()> {
    match plan {
        ServeDhtPlan::NotPublished(reason) if requested => Err(anyhow::anyhow!(
            "DHT publishing was requested (--manifest-url or a --dht-* flag) \
             but cannot happen: {reason}"
        )),
        _ => Ok(()),
    }
}

/// Default DHT listener: the address the HTTP listener binds, ephemeral port.
/// A host name is resolved the way `TcpListener::bind` resolves it (first
/// address), so `--bind localhost` keeps the DHT node on loopback.
/// Wildcard binds (`0.0.0.0` / `::`) require an explicit `--dht-listen` so
/// passing `--manifest-url` never silently exposes a wildcard DHT listener.
fn default_dht_listen(bind: &str) -> Result<String> {
    let ip = match bind.parse::<std::net::IpAddr>() {
        Ok(ip) => ip,
        Err(_) => {
            use std::net::ToSocketAddrs;
            (bind, 0u16)
                .to_socket_addrs()
                .with_context(|| format!("resolve --bind {bind:?} for the DHT listener"))?
                .next()
                .with_context(|| {
                    format!("--bind {bind:?} resolves to no address; pass --dht-listen")
                })?
                .ip()
        }
    };
    anyhow::ensure!(
        !ip.is_unspecified(),
        "--bind {bind} is a wildcard address; pass an explicit --dht-listen /ip4|ip6/<addr>/tcp/<port>"
    );
    Ok(match ip {
        std::net::IpAddr::V4(ip) => format!("/ip4/{ip}/tcp/0"),
        std::net::IpAddr::V6(ip) => format!("/ip6/{ip}/tcp/0"),
    })
}

/// Strict bootstrap multiaddr check matching `phase-discover`:
/// `/ip4|ip6/<addr>/tcp/<port>/p2p/<peer-id>` with no extra protocols.
fn validate_dht_bootstrap(peer: &str) -> Result<()> {
    let addr: Multiaddr = peer.parse().context("invalid --dht-bootstrap multiaddr")?;
    let mut protocols = addr.iter();
    anyhow::ensure!(
        matches!(protocols.next(), Some(Protocol::Ip4(_) | Protocol::Ip6(_)))
            && matches!(protocols.next(), Some(Protocol::Tcp(_)))
            && matches!(protocols.next(), Some(Protocol::P2p(_)))
            && protocols.next().is_none(),
        "--dht-bootstrap must be /ip4|ip6/<addr>/tcp/<port>/p2p/<peer-id>"
    );
    Ok(())
}

/// Resolve an existing ancestor directory so symlinked/relative paths can be
/// checked against the served `--artifacts` directory even before creation.
fn resolve_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("resolve current directory")?
            .join(path)
    };
    let mut cur = abs.as_path();
    let mut tail = Vec::new();
    loop {
        if cur.exists() {
            let mut resolved = std::fs::canonicalize(cur)
                .with_context(|| format!("canonicalize {}", cur.display()))?;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return Ok(resolved);
        }
        let Some(name) = cur.file_name() else {
            return Ok(abs);
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(abs);
        };
        cur = parent;
    }
}

/// Validate `--dht-identity` placement and permissions without mutating an
/// existing parent directory's permissions, and refuse identities inside the
/// HTTP-served `--artifacts` tree.
fn load_or_create_serve_dht_identity(
    path: &Path,
    artifacts_dir: Option<&Path>,
) -> Result<NodeIdentity> {
    if let Some(artifacts) = artifacts_dir {
        let resolved_key = resolve_existing_ancestor(path)?;
        let resolved_artifacts = resolve_existing_ancestor(artifacts)?;
        anyhow::ensure!(
            !resolved_key.starts_with(&resolved_artifacts),
            "--dht-identity {} must not live inside served --artifacts directory {}",
            path.display(),
            artifacts.display()
        );
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            anyhow::ensure!(
                !meta.file_type().is_symlink() && meta.file_type().is_file(),
                "--dht-identity {} must be a regular file (not a symlink or directory)",
                path.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = meta.permissions().mode() & 0o777;
                anyhow::ensure!(
                    mode & 0o077 == 0,
                    "--dht-identity {} has unsafe permissions {:04o} (expected 0600)",
                    path.display(),
                    mode
                );
            }
            NodeIdentity::load(path).context("load --dht-identity")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    std::fs::create_dir_all(parent).context("create --dht-identity directory")?;
                }
            }
            let identity = NodeIdentity::generate();
            let raw = identity.signing_key().to_bytes();
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(path).context("create --dht-identity")?;
            use std::io::Write;
            file.write_all(&raw).context("write --dht-identity")?;
            file.sync_all().context("sync --dht-identity")?;
            Ok(identity)
        }
        Err(error) => Err(error).context("stat --dht-identity"),
    }
}

/// phase-discover dials only TCP over a literal IP, so the provider listens
/// only on such an address: every address it reports is one clients can use.
fn validate_dht_listen(listen: &str) -> Result<()> {
    let addr: Multiaddr = listen
        .parse()
        .with_context(|| format!("invalid --dht-listen multiaddr {listen:?}"))?;
    let mut protocols = addr.iter();
    anyhow::ensure!(
        matches!(protocols.next(), Some(Protocol::Ip4(_) | Protocol::Ip6(_)))
            && matches!(protocols.next(), Some(Protocol::Tcp(_)))
            && protocols.next().is_none(),
        "--dht-listen {listen:?} must be /ip4|ip6/<addr>/tcp/<port>"
    );
    Ok(())
}

fn is_loopback_multiaddr(addr: &Multiaddr) -> bool {
    match addr.iter().next() {
        Some(Protocol::Ip4(ip)) => ip.is_loopback(),
        Some(Protocol::Ip6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// A running phase-net node that publishes the provider's manifest record.
struct ServeDhtNode {
    discovery: Arc<Discovery>,
    /// Bound listen addresses with `/p2p/<peer-id>` appended, non-loopback
    /// addresses first.
    dialable: Vec<Multiaddr>,
}

/// How long the bound address list must stay unchanged before it is
/// reported. A wildcard listener announces one address per interface, each
/// in its own swarm event.
const DHT_LISTEN_SETTLE: Duration = Duration::from_millis(250);

async fn start_serve_dht_node(
    listen: &str,
    bootstrap: &[String],
    identity: Option<&Path>,
    artifacts_dir: Option<&Path>,
    no_mdns: bool,
) -> Result<ServeDhtNode> {
    validate_dht_listen(listen)?;
    for peer in bootstrap {
        validate_dht_bootstrap(peer)?;
    }
    let identity = identity
        .map(|path| load_or_create_serve_dht_identity(path, artifacts_dir))
        .transpose()?;
    // Extends the `plasmd start` pattern: a node with no registered execution
    // handler never advertises a callable worker. When no `--dht-bootstrap`
    // peers are configured (local LAN boot provider), disable public cloud
    // relay/AutoNAT/rendezvous clients so the LAN provider stays local.
    // Honor `--no-mdns` for libp2p mDNS too so boot providers do not show up as
    // Nearby LUCID devices on the LAN.
    let reachability = if bootstrap.is_empty() {
        phase_net::ReachabilityConfig {
            mdns_enabled: !no_mdns,
            relay_client: false,
            dcutr: false,
            autonat_client: false,
            rendezvous_client: false,
            ..phase_net::ReachabilityConfig::default()
        }
    } else {
        phase_net::ReachabilityConfig {
            mdns_enabled: !no_mdns,
            ..phase_net::ReachabilityConfig::default()
        }
    };
    let discovery = Discovery::new_with_reachability(
        DiscoveryConfig {
            listen_addr: listen.to_string(),
            bootstrap_peers: bootstrap.to_vec(),
            capabilities: PeerCapabilities {
                supported_kinds: Vec::new(),
                ..PeerCapabilities::default()
            },
            identity,
        },
        reachability,
    )?;
    if let Err(error) = discovery.listen(listen).await {
        discovery.shutdown().await;
        return Err(error.context("start DHT listener"));
    }
    let peer = *discovery.local_peer_id();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut bound: Vec<Multiaddr> = Vec::new();
    let mut unchanged_since = tokio::time::Instant::now();
    loop {
        let current = discovery.listen_addrs().await?;
        let now = tokio::time::Instant::now();
        if current != bound {
            bound = current;
            unchanged_since = now;
        } else if !bound.is_empty() && now - unchanged_since >= DHT_LISTEN_SETTLE {
            break;
        }
        if now >= deadline {
            if bound.is_empty() {
                discovery.shutdown().await;
                anyhow::bail!("DHT node reported no listen address within 5s");
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // A script reading the first line should get an address other hosts can dial.
    bound.sort_by_key(is_loopback_multiaddr);
    if !bootstrap.is_empty() {
        if let Err(error) = discovery.bootstrap().await {
            warn!("DHT bootstrap failed: {error:#}");
        }
    }
    let dialable = bound
        .into_iter()
        .map(|addr| addr.with(Protocol::P2p(peer)))
        .collect();
    Ok(ServeDhtNode {
        discovery: Arc::new(discovery),
        dialable,
    })
}

/// Wait until the HTTP server accepts TCP connections, or report why it exited.
/// With port 0 the bound port is unknown, so only an early exit is detected.
async fn wait_for_http(
    bind: &str,
    port: u16,
    server: &mut tokio::task::JoinHandle<Result<()>>,
) -> Result<()> {
    let probes = if port == 0 { 4 } else { 200 };
    let host = match bind.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) if ip.is_unspecified() => "127.0.0.1".to_string(),
        Ok(std::net::IpAddr::V6(ip)) if ip.is_unspecified() => "::1".to_string(),
        _ => bind.to_string(),
    };
    for _ in 0..probes {
        if server.is_finished() {
            return Err(match server.await {
                Ok(Ok(())) => anyhow::anyhow!("HTTP server exited before it was ready"),
                Ok(Err(error)) => error,
                Err(error) => anyhow::anyhow!("HTTP server task failed: {error}"),
            });
        }
        if port != 0
            && tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if port == 0 {
        return Ok(());
    }
    anyhow::bail!("HTTP server did not accept connections within 5s")
}

/// Runtime-only configuration. Never serialize or debug-print a signing seed
/// as part of the legacy provider settings.
struct ProviderConfig {
    http: plasm::provider::ProviderConfig,
    time_signing_key: Option<[u8; 32]>,
}

impl ProviderConfig {
    async fn run(self) -> Result<()> {
        let server = ProviderServer::new(self.http);
        let Some(seed) = self.time_signing_key else {
            return server.run().await;
        };
        let key = SigningKey::from_bytes(&seed);
        phase_artifact_server::server::with_time_signer(
            key.verifying_key().as_bytes(),
            move |message| BASE64.encode(key.sign(message).to_bytes()),
            server.run(),
        )
        .await
    }
}

fn read_signing_seed(path: &Path, artifacts: &Path, addr_file: Option<&Path>) -> Result<[u8; 32]> {
    let resolved = std::fs::canonicalize(path)?;
    anyhow::ensure!(
        !resolved.starts_with(resolve_existing_ancestor(artifacts)?),
        "Signing keys must be outside the served artifacts directory"
    );
    if let Some(output) = addr_file {
        anyhow::ensure!(
            resolved != resolve_existing_ancestor(output)?,
            "--dht-addr-file would overwrite a signing key"
        );
    }
    let meta = std::fs::metadata(&resolved)?;
    anyhow::ensure!(
        meta.is_file() && meta.len() <= 4096,
        "Expected a 32-byte raw or PKCS#8 Ed25519 private key file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "Signing key must not be readable by group or other (chmod 600)"
        );
    }
    let raw = std::fs::read(&resolved)?;
    if raw.len() == 32 {
        return Ok(raw.try_into().expect("checked 32 bytes"));
    }
    // RFC 8410 Ed25519 PKCS#8 v1 PrivateKeyInfo (48 bytes: fixed 16-byte prefix + 32-byte seed).
    const ED25519_PKCS8_PREFIX: &[u8] = &[
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let der = if let Ok(text) = std::str::from_utf8(&raw) {
        if let Some(rest) = text.trim().strip_prefix("-----BEGIN PRIVATE KEY-----") {
            let body: String = rest
                .strip_suffix("-----END PRIVATE KEY-----")
                .context("Malformed PEM private key")?
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            BASE64
                .decode(body)
                .context("Invalid Base64 in PEM private key")?
        } else {
            raw
        }
    } else {
        raw
    };
    anyhow::ensure!(
        der.len() == 48 && der.starts_with(ED25519_PKCS8_PREFIX),
        "Expected a raw 32-byte seed or RFC 8410 Ed25519 PKCS#8 private key"
    );
    Ok(der[16..48].try_into().expect("checked 32-byte seed"))
}

async fn publish_serve_manifest(
    discovery: &Discovery,
    record: &mut phase_artifact_server::ManifestRecord,
    signing_key: Option<&SigningKey>,
) -> Result<()> {
    record.created_at = chrono::Utc::now().to_rfc3339();
    if let Some(key) = signing_key {
        phase_artifact_server::sign_manifest_record(
            record,
            key.verifying_key().as_bytes(),
            |message| BASE64.encode(key.sign(message).to_bytes()),
        )?;
    }
    discovery
        .publish_kad_record(record.key().to_vec(), record.to_bytes()?)
        .await
        .context("publish DHT manifest record")
}

/// Retry while the routing table warms up, then refresh every half TTL.
fn spawn_manifest_refresh(
    discovery: Arc<Discovery>,
    mut record: phase_artifact_server::ManifestRecord,
    signing_key: Option<SigningKey>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now();
        let period = Duration::from_secs(phase_artifact_server::MANIFEST_REFRESH_INTERVAL);
        let mut interval = tokio::time::interval_at(start + period, period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut startup = [5, 30].into_iter();
        loop {
            if let Some(seconds) = startup.next() {
                tokio::time::sleep_until(start + Duration::from_secs(seconds)).await;
            } else {
                interval.tick().await;
            }
            if let Err(error) =
                publish_serve_manifest(&discovery, &mut record, signing_key.as_ref()).await
            {
                warn!("DHT manifest refresh failed: {error:#}");
            }
        }
    })
}

/// Write one dialable multiaddr per line atomically via an exclusively
/// created random temporary file, so predictable `.tmp` symlinks cannot
/// redirect or truncate unrelated files.
fn write_dht_addr_file(path: &Path, addrs: &[Multiaddr]) -> Result<()> {
    use std::io::Write;
    let body: String = addrs.iter().map(|addr| format!("{addr}\n")).collect();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dht-addrs");
    let pid = std::process::id();
    let mut temp_path = None;
    let mut file = None;
    for attempt in 0..32u32 {
        let nonce: u64 = rand::random();
        let candidate = parent.join(format!(".{stem}.{pid}.{nonce:016x}.{attempt}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("create temp --dht-addr-file"),
        }
    }
    let (Some(temp), Some(mut opened)) = (temp_path, file) else {
        anyhow::bail!("could not allocate unique temp file for --dht-addr-file");
    };
    let write_result = (|| -> Result<()> {
        opened
            .write_all(body.as_bytes())
            .context("write --dht-addr-file")?;
        opened.sync_all().context("sync --dht-addr-file")?;
        drop(opened);
        std::fs::rename(&temp, path).context("publish --dht-addr-file")?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_result
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let quiet = matches!(&cli.command, Commands::Run { quiet: true, .. });
    let circle = matches!(&cli.command, Commands::Circle { .. });
    let serve = matches!(&cli.command, Commands::Serve { .. });
    let filter = if quiet {
        tracing_subscriber::EnvFilter::new("off")
    } else if circle && std::env::var_os("RUST_LOG").is_none() {
        // Trusted Circle logs are metadata only by default: transport-level
        // logs name PeerIds and addresses, so they need an explicit RUST_LOG.
        tracing_subscriber::EnvFilter::new("plasmd=info,plasm=info")
    } else if serve && std::env::var_os("RUST_LOG").is_none() {
        // The transport logs peer identities and interface addresses. Only
        // enable the metadata-free publication events for boot providers.
        tracing_subscriber::EnvFilter::new("plasmd=info,phase_net::publication=info")
    } else {
        tracing_subscriber::EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into())
    };
    // Keep stdout reserved for the guest's exact output or the CLI's JSON.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(!circle || std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();

    match cli.command {
        Commands::Init { path } => {
            let config_path = if let Some(p) = path {
                let path = std::path::PathBuf::from(p);
                let config = Config::default();
                config.save(&path)?;
                path
            } else {
                Config::init_user_config()?
            };

            println!("Initialized config at: {}", config_path.display());
            println!("\nDefault config:");
            println!("{}", serde_json::to_string_pretty(&Config::default())?);
            println!("\nEdit this file to configure:");
            println!("  - listen_addrs: Addresses to listen on");
            println!("  - peer_addrs: Peers to connect to on startup");
            println!("  - bootstrap_peers: DHT bootstrap nodes");

            Ok(())
        }
        Commands::Start {
            config,
            listen,
            peer,
        } => {
            // Load config from file (with fallback chain)
            let mut cfg = Config::load_or_default(config.as_deref())?;

            // CLI flags override config file
            if !listen.is_empty() {
                cfg.listen_addrs = listen;
            }
            if !peer.is_empty() {
                cfg.peer_addrs = peer;
            }

            // Determine listen addresses (use default if empty)
            let listen_addrs = if cfg.listen_addrs.is_empty() {
                vec!["/ip4/0.0.0.0/tcp/0".to_string()]
            } else {
                cfg.listen_addrs.clone()
            };

            info!("Starting plasmd");
            if let Some(user_config) = Config::default_user_config_path() {
                info!("Config search path: {}", user_config.display());
            }

            // Load (or, on first run, generate-and-persist) the node's
            // Ed25519 identity. This fixes the long-standing ephemeral-key
            // bug — peer-id is now stable across restarts.
            let identity_path = default_identity_path()?;
            let node_identity = NodeIdentity::load_or_create(&identity_path)?;
            info!(
                "Loaded persistent node identity from {}",
                identity_path.display()
            );

            // Create discovery configuration
            let disc_config = DiscoveryConfig {
                identity: Some(node_identity),
                // This legacy discovery-only command has not registered a
                // signed execution handler. Never advertise a callable worker.
                capabilities: PeerCapabilities {
                    supported_kinds: Vec::new(),
                    ..PeerCapabilities::default()
                },
                ..DiscoveryConfig::default()
            };

            // Create discovery service
            let mut discovery = Discovery::new(disc_config)?;

            // Start listening on configured addresses. After phase-core M2
            // these are async — `Discovery` drives the swarm on an internal
            // task and the public API is command-channel based.
            for addr in &listen_addrs {
                discovery.listen(addr).await?;
            }

            // Bootstrap DHT
            discovery.bootstrap().await?;

            // Advertise this node's capabilities
            discovery.advertise_capabilities().await?;

            info!(
                "Phase daemon started. Peer ID: {}",
                discovery.local_peer_id()
            );
            info!("Capabilities: {:?}", discovery.capabilities());

            // Dial configured peers
            for peer_addr in &cfg.peer_addrs {
                info!("Connecting to peer: {}", peer_addr);
                if let Err(e) = discovery.dial_peer(peer_addr).await {
                    warn!("Failed to dial peer {}: {}", peer_addr, e);
                } else {
                    info!("Dialing initiated to: {}", peer_addr);
                }
            }

            // Run event loop
            discovery.run().await?;

            Ok(())
        }
        Commands::Run {
            wasm_file,
            args,
            quiet,
        } => {
            if !quiet {
                info!("Executing WASM file: {}", wasm_file);
            }

            let wasm_bytes = read_bounded(
                std::fs::File::open(&wasm_file)?,
                MAX_WASM_BYTES,
                "WASM module",
            )?;
            // Explicitly capture redirected input; an interactive terminal does
            // not become a guest device and cannot block the sandbox.
            let input = read_cli_stdin()?;
            let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let result = Wasm3Runtime::new()
                .execute_bounded(
                    &wasm_bytes,
                    &args_refs,
                    &input,
                    Duration::from_secs(300),
                    Arc::new(AtomicBool::new(false)),
                )
                .await?;

            let mut stdout = std::io::stdout().lock();
            stdout.write_all(result.stdout.as_bytes())?;
            stdout.flush()?;
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(result.stderr.as_bytes())?;
            stderr.flush()?;

            std::process::exit(result.exit_code as i32);
        }
        Commands::Compute {
            wasm_file,
            artifacts,
            identity,
        } => {
            let input = read_cli_stdin()?;
            let identity = local_compute_identity(identity.as_deref())?;
            let report = local_compute(&wasm_file, &artifacts, input, identity).await?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        Commands::ExecuteJob { wasm_file, args } => {
            use sha2::{Digest, Sha256};

            info!("Executing job from: {}", wasm_file);

            // Load WASM file
            let wasm_bytes = read_bounded(
                std::fs::File::open(&wasm_file)?,
                MAX_WASM_BYTES,
                "WASM module",
            )?;

            // Compute module hash
            let mut hasher = Sha256::new();
            hasher.update(&wasm_bytes);
            let module_hash = format!("sha256:{}", hex::encode(hasher.finalize()));

            // Create job request
            let request = JobRequest::new(
                format!("job-{}", uuid::Uuid::new_v4()),
                module_hash,
                wasm_bytes,
                args,
                JobRequirements {
                    cpu_cores: 1,
                    memory_mb: 128,
                    timeout_seconds: 30,
                    arch: std::env::consts::ARCH.to_string(),
                    wasm_runtime: format!("wasmtime-{}", env!("CARGO_PKG_VERSION")),
                },
            );

            // Create execution handler with a fresh signing key
            use ed25519_dalek::SigningKey;
            use rand::RngCore;
            let mut secret_bytes = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut secret_bytes);
            let signing_key = SigningKey::from_bytes(&secret_bytes);
            let handler = ExecutionHandler::new(signing_key);

            // Execute job
            let result = handler.execute_job(request).await?;

            // Output result as JSON
            let json_output = serde_json::json!({
                "job_id": result.job_id,
                "exit_code": result.exit_code,
                "stdout": result.stdout,
                "stderr": result.stderr,
                "receipt": serde_json::from_str::<serde_json::Value>(&result.receipt_json)?
            });

            println!("{}", serde_json::to_string_pretty(&json_output)?);

            Ok(())
        }
        Commands::Serve {
            artifacts,
            channel,
            arch,
            port,
            bind,
            no_dht,
            no_mdns,
            manifest_url,
            time_signing_key,
            dht_signing_key,
            dht_min_generation,
            dht_manifest_sha256,
            dht_listen,
            dht_bootstrap,
            dht_addr_file,
            dht_identity,
        } => {
            // Build provider config
            let config = plasm::provider::ProviderConfig {
                enabled: true,
                bind_addr: bind,
                port,
                artifacts_dir: artifacts.unwrap_or_else(|| {
                    // Use the default_artifacts_dir from config module
                    #[cfg(target_os = "linux")]
                    {
                        PathBuf::from("/var/lib/plasm/artifacts")
                    }
                    #[cfg(target_os = "macos")]
                    {
                        dirs::data_local_dir()
                            .map(|mut path| {
                                path.push("plasm");
                                path.push("artifacts");
                                path
                            })
                            .unwrap_or_else(|| PathBuf::from("/usr/local/var/plasm/artifacts"))
                    }
                    #[cfg(target_os = "windows")]
                    {
                        dirs::data_local_dir()
                            .map(|mut path| {
                                path.push("plasm");
                                path.push("artifacts");
                                path
                            })
                            .unwrap_or_else(|| PathBuf::from("C:\\ProgramData\\plasm\\artifacts"))
                    }
                    #[cfg(not(any(
                        target_os = "linux",
                        target_os = "macos",
                        target_os = "windows"
                    )))]
                    {
                        PathBuf::from("/var/lib/plasm/artifacts")
                    }
                }),
                channel,
                arch: arch.unwrap_or_else(|| {
                    // Auto-detect architecture
                    #[cfg(target_arch = "x86_64")]
                    {
                        "x86_64".to_string()
                    }
                    #[cfg(target_arch = "aarch64")]
                    {
                        "aarch64".to_string()
                    }
                    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                    {
                        std::env::consts::ARCH.to_string()
                    }
                }),
            };

            let load_seed = |path: &Path| {
                read_signing_seed(path, &config.artifacts_dir, dht_addr_file.as_deref())
            };
            let time_signing_key = time_signing_key
                .as_deref()
                .map(load_seed)
                .transpose()
                .context("load --time-signing-key")?;
            let dht_signing_key = dht_signing_key
                .as_deref()
                .map(load_seed)
                .transpose()
                .context("load --dht-signing-key")?
                .map(|seed| SigningKey::from_bytes(&seed));
            if let Some(hash) = &dht_manifest_sha256 {
                anyhow::ensure!(
                    phase_artifact_server::dht::valid_digest(hash),
                    "Expected --dht-manifest-sha256 sha256:<64 hex>"
                );
            }
            let dht_plan = plan_serve_dht(
                no_dht,
                manifest_url.as_deref(),
                &config.bind_addr,
                config.port,
                &config.channel,
                &config.arch,
            )?;
            require_requested_dht(
                &dht_plan,
                manifest_url.is_some()
                    || dht_signing_key.is_some()
                    || dht_listen.is_some()
                    || !dht_bootstrap.is_empty()
                    || dht_addr_file.is_some()
                    || dht_identity.is_some(),
            )?;
            let dht_listen_resolved = match &dht_plan {
                ServeDhtPlan::Publish { .. } => {
                    let listen = match &dht_listen {
                        Some(listen) => {
                            validate_dht_listen(listen)?;
                            listen.clone()
                        }
                        None => default_dht_listen(&config.bind_addr)?,
                    };
                    for peer in &dht_bootstrap {
                        validate_dht_bootstrap(peer)?;
                    }
                    Some(listen)
                }
                ServeDhtPlan::Disabled | ServeDhtPlan::NotPublished(_) => None,
            };
            let dht_node = match &dht_listen_resolved {
                Some(listen) => Some(
                    start_serve_dht_node(
                        listen,
                        &dht_bootstrap,
                        dht_identity.as_deref(),
                        Some(config.artifacts_dir.as_path()),
                        no_mdns,
                    )
                    .await?,
                ),
                None => None,
            };
            if let Some(path) = &dht_addr_file {
                // Remove any stale file only after DHT configuration is validated
                // and the new node is ready to publish its fresh addresses.
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        if let Some(node) = dht_node {
                            node.discovery.shutdown().await;
                        }
                        return Err(error).context("remove stale --dht-addr-file");
                    }
                }
            }

            // Report DNS-SD honestly: ask the advertiser instead of assuming it runs.
            let mut dns_sd_advertiser = None;
            let mdns_status = if no_mdns {
                "disabled"
            } else {
                match phase_artifact_server::MdnsAdvertiser::new(
                    phase_artifact_server::MdnsConfig::new(
                        config.port,
                        &config.channel,
                        &config.arch,
                    ),
                ) {
                    Ok(advertiser) => {
                        dns_sd_advertiser = Some(advertiser);
                        "advertising"
                    }
                    Err(_) => "unavailable (no DNS-SD support)",
                }
            };
            let dht_status = match &dht_plan {
                ServeDhtPlan::Disabled => "disabled",
                ServeDhtPlan::NotPublished(_) => "off (not publishable)",
                ServeDhtPlan::Publish { .. } => "publishing",
            };

            // Display startup banner
            println!("╔══════════════════════════════════════════════╗");
            println!("║           Phase Boot Provider                ║");
            println!("╠══════════════════════════════════════════════╣");
            println!(
                "║ HTTP:     http://{}:{:<21} ║",
                config.bind_addr, config.port
            );
            println!(
                "║ Artifacts: {:<33} ║",
                config
                    .artifacts_dir
                    .display()
                    .to_string()
                    .chars()
                    .take(33)
                    .collect::<String>()
            );
            println!("║ Channel:  {:<34} ║", config.channel);
            println!("║ Arch:     {:<34} ║", config.arch);
            println!("║ DHT:      {:<34} ║", dht_status);
            println!("║ mDNS:     {:<34} ║", mdns_status);
            println!("╚══════════════════════════════════════════════╝");
            if let ServeDhtPlan::NotPublished(reason) = &dht_plan {
                println!("DHT: not published: {reason}");
            }
            if !no_mdns && dns_sd_advertiser.is_none() {
                println!(
                    "mDNS: DNS-SD ({}) advertisement is not implemented; nothing is advertised",
                    phase_artifact_server::MDNS_SERVICE_TYPE
                );
            }
            if let Some(node) = &dht_node {
                if node.discovery.mdns_enabled() {
                    println!(
                        "mDNS: the DHT node runs libp2p LAN peer discovery (use --no-mdns to disable)"
                    );
                }
            }
            println!();

            let probe = (config.bind_addr.clone(), config.port);
            let (record_channel, record_arch) = (config.channel.clone(), config.arch.clone());

            // Create and run server
            let server = ProviderConfig {
                http: config,
                time_signing_key,
            };
            let mut http = tokio::spawn(server.run());

            let mut refresh = None;
            if let (
                Some(node),
                ServeDhtPlan::Publish {
                    manifest_url,
                    http_addr,
                },
            ) = (&dht_node, &dht_plan)
            {
                let mut record = phase_artifact_server::ManifestRecord::for_manifest_url(
                    record_channel,
                    record_arch,
                    manifest_url.clone(),
                    http_addr.clone(),
                    env!("CARGO_PKG_VERSION").to_string(),
                );
                record.min_generation = dht_min_generation;
                record.manifest_sha256 = dht_manifest_sha256;
                let published = async {
                    // Publish only once the advertised server answers.
                    wait_for_http(&probe.0, probe.1, &mut http).await?;
                    publish_serve_manifest(&node.discovery, &mut record, dht_signing_key.as_ref())
                        .await?;
                    println!(
                        "DHT record: {} -> {}",
                        String::from_utf8_lossy(record.key().as_ref()),
                        record.manifest_url
                    );
                    if record.manifest_url.starts_with("http://") {
                        println!(
                            "DHT note: http:// URLs are accepted only by phase-discover \
                             --local-provider, and only on loopback or private LAN hosts"
                        );
                    }
                    for addr in &node.dialable {
                        println!("DHT bootstrap: {addr}");
                    }
                    if let Some(path) = &dht_addr_file {
                        write_dht_addr_file(path, &node.dialable)?;
                    }
                    anyhow::Ok(())
                }
                .await;
                if let Err(error) = published {
                    http.abort();
                    node.discovery.shutdown().await;
                    return Err(error);
                }
                refresh = Some(spawn_manifest_refresh(
                    Arc::clone(&node.discovery),
                    record,
                    dht_signing_key,
                ));
            }

            let result = (&mut http).await;
            if let Some(refresh) = refresh {
                refresh.abort();
            }
            if let Some(node) = &dht_node {
                node.discovery.shutdown().await;
            }
            result.context("HTTP server task failed")?
        }
        Commands::Provider { command } => {
            match command {
                ProviderCommands::Status { json, addr } => {
                    // Query provider status endpoint
                    let status_url = format!("{}/status", addr);
                    let client = reqwest::Client::new();

                    match client.get(&status_url).send().await {
                        Ok(response) => {
                            if response.status().is_success() {
                                let status: serde_json::Value = response.json().await?;

                                if json {
                                    println!("{}", serde_json::to_string_pretty(&status)?);
                                } else {
                                    // Human-friendly output
                                    println!("Provider Status:");
                                    println!(
                                        "  Name:     {}",
                                        status["name"].as_str().unwrap_or("unknown")
                                    );
                                    println!(
                                        "  Version:  {}",
                                        status["version"].as_str().unwrap_or("unknown")
                                    );
                                    println!(
                                        "  Channel:  {}",
                                        status["channel"].as_str().unwrap_or("unknown")
                                    );
                                    println!(
                                        "  Arch:     {}",
                                        status["arch"].as_str().unwrap_or("unknown")
                                    );
                                    println!(
                                        "  Uptime:   {}s",
                                        status["uptime_seconds"].as_u64().unwrap_or(0)
                                    );
                                    println!();
                                    println!("Health:");
                                    println!(
                                        "  Status:             {}",
                                        status["health"]["status"].as_str().unwrap_or("unknown")
                                    );
                                    println!(
                                        "  Artifacts readable: {}",
                                        status["health"]["artifacts_readable"]
                                            .as_bool()
                                            .unwrap_or(false)
                                    );
                                    println!(
                                        "  Disk space ok:      {}",
                                        status["health"]["disk_space_ok"]
                                            .as_bool()
                                            .unwrap_or(false)
                                    );
                                    println!();
                                    println!("Metrics:");
                                    println!(
                                        "  Requests total:     {}",
                                        status["metrics"]["requests_total"].as_u64().unwrap_or(0)
                                    );
                                    println!(
                                        "  Bytes served total: {}",
                                        status["metrics"]["bytes_served_total"]
                                            .as_u64()
                                            .unwrap_or(0)
                                    );
                                }
                            } else {
                                eprintln!("Error: Provider returned status {}", response.status());
                                std::process::exit(1);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error connecting to provider at {}: {}", addr, e);
                            eprintln!("Is the provider running? Try: plasmd serve");
                            std::process::exit(1);
                        }
                    }

                    Ok(())
                }
                ProviderCommands::List { addr } => {
                    // Query provider manifest endpoint
                    let manifest_url = format!("{}/manifest.json", addr);
                    let client = reqwest::Client::new();

                    match client.get(&manifest_url).send().await {
                        Ok(response) => {
                            if response.status().is_success() {
                                let manifest: serde_json::Value = response.json().await?;

                                println!("Available Artifacts:");
                                println!(
                                    "  Channel: {}",
                                    manifest["channel"].as_str().unwrap_or("unknown")
                                );
                                println!(
                                    "  Arch:    {}",
                                    manifest["arch"].as_str().unwrap_or("unknown")
                                );
                                println!();

                                if let Some(artifacts) = manifest["artifacts"].as_object() {
                                    // Manifest uses object format: {"kernel": {...}, "initramfs": {...}}
                                    for (name, artifact) in artifacts {
                                        let size = artifact["size_bytes"].as_u64().unwrap_or(0);
                                        let hash = artifact["hash"].as_str().unwrap_or("unknown");
                                        let url = artifact["download_url"].as_str().unwrap_or("");

                                        println!("  {} ({} bytes)", name, size);
                                        println!("    Hash: {}", hash);
                                        if !url.is_empty() {
                                            println!("    URL:  {}", url);
                                        }
                                        println!();
                                    }

                                    println!("Total: {} artifacts", artifacts.len());
                                } else {
                                    println!("  No artifacts found");
                                }
                            } else {
                                eprintln!("Error: Provider returned status {}", response.status());
                                std::process::exit(1);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error connecting to provider at {}: {}", addr, e);
                            eprintln!("Is the provider running? Try: plasmd serve");
                            std::process::exit(1);
                        }
                    }

                    Ok(())
                }
            }
        }
        Commands::Circle { command } => run_circle(command).await,
        Commands::Version => {
            println!("plasmd version {}", env!("CARGO_PKG_VERSION"));
            println!("Phase Open MVP - Local WASM Execution");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_cli_input_accepts_exact_limit_and_rejects_more() {
        assert_eq!(read_bounded(&b"123"[..], 3, "input").unwrap(), b"123");
        assert!(read_bounded(&b"1234"[..], 3, "input").is_err());
    }

    #[test]
    fn stdin_deadline_preserves_closed_pipe_bytes_and_size_limit() {
        let deadline = Duration::from_secs(1);
        assert_eq!(
            read_stdin_with_deadline(&b"abc\n\0"[..], 5, deadline).unwrap(),
            b"abc\n\0"
        );
        assert!(read_stdin_with_deadline(&b"abcdef"[..], 5, deadline)
            .unwrap_err()
            .to_string()
            .contains("exceeds"));
    }

    #[test]
    fn stdin_deadline_rejects_partial_input_without_eof() {
        struct OpenPipe(mpsc::Receiver<()>);
        impl Read for OpenPipe {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                // The test will not close the writer until after the deadline.
                // No scheduling race can turn this into a successful EOF.
                let _ = self.0.recv();
                Ok(0)
            }
        }
        let (writer, pipe) = mpsc::channel();
        let reader = (&b"partial"[..]).chain(OpenPipe(pipe));
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = result_tx.send(read_stdin_with_deadline(
                reader,
                128,
                Duration::from_millis(30),
            ));
        });
        // Keep a separate watchdog so a regression to blocking stdin cannot
        // hang the test suite. The writer is deliberately held open until
        // the deadline result (or the watchdog failure) is received.
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        drop(writer);
        assert!(result
            .expect("stdin deadline failed to return")
            .unwrap_err()
            .to_string()
            .contains("read timed out"));
    }

    #[test]
    fn circle_commands_are_explicit_and_never_imply_sharing() {
        // Submitting needs a peer and an exact CID; it has no serving flags.
        assert!(Cli::try_parse_from([
            "plasmd",
            "circle",
            "submit",
            "--identity",
            "node.key",
            "--module-cid",
            "00"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "plasmd",
            "circle",
            "submit",
            "--peer",
            "/ip4/127.0.0.1/tcp/1",
            "--identity",
            "node.key",
            "--module-cid",
            "00",
            "--share"
        ])
        .is_err());
        // Serving has no switch of its own: only the operator's config shares.
        assert!(Cli::try_parse_from([
            "plasmd",
            "circle",
            "serve",
            "--config",
            "plasm.json",
            "-a",
            "store",
            "--identity",
            "node.key",
            "--share"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["plasmd", "circle", "share", "--config", "c", "maybe"]).is_err()
        );
        assert!(matches!(
            Cli::try_parse_from(["plasmd", "circle", "share", "--config", "c", "off"])
                .unwrap()
                .command,
            Commands::Circle {
                command: CircleCommands::Share {
                    state: ShareState::Off,
                    ..
                }
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn circle_artifact_store_must_be_owner_private_and_not_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        open_private_store(&store).unwrap();
        ensure_private_store_dir(&store).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_store_dir(&store)
            .unwrap_err()
            .to_string()
            .contains("owner-private"));
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&store, &link).unwrap();
        assert!(ensure_private_store_dir(&link).is_err());
        assert!(open_private_store(&link).is_err());
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "Trusted Circle sharing is withheld off Unix")]
    fn circle_grant_share_revoke_keep_consent_explicit_and_fail_closed() {
        use plasm::network::circle::fixtures;

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("plasm.json");
        let artifacts = dir.path().join("artifacts");
        let key_path = dir.path().join("node.key");
        NodeIdentity::generate().save(&key_path).unwrap();
        let module_path = dir.path().join("sum.wasm");
        let module = fixtures::assemble(fixtures::SUM_WAT).unwrap();
        std::fs::write(&module_path, &module).unwrap();
        let peer = hex::encode(NodeIdentity::generate().verifying_key().to_bytes());

        // Granting never turns sharing on.
        circle_grant(
            &config,
            Some(&key_path),
            Some(&artifacts),
            vec![peer.clone()],
            std::slice::from_ref(&module_path),
        )
        .unwrap();
        let policy = Config::load(&config).unwrap().circle_wasm_policy().unwrap();
        assert!(!policy.share_wasm);
        assert_eq!(policy.submitters, std::slice::from_ref(&peer));
        assert_eq!(policy.approved_module_cids, [BlobId::from_content(&module)]);
        assert!(ArtifactStore::new(artifacts.clone())
            .unwrap()
            .get_blob_path(&BlobId::from_content(&module))
            .is_some());

        circle_share(&config, ShareState::On).unwrap();
        assert!(
            Config::load(&config)
                .unwrap()
                .circle_wasm_policy()
                .unwrap()
                .share_wasm
        );
        circle_share(&config, ShareState::Off).unwrap();
        assert!(!Config::load(&config).unwrap().share_wasm);
        circle_share(&config, ShareState::On).unwrap();

        // Withdrawing the last circle peer also withdraws consent.
        circle_revoke(&config, &[peer], &[]).unwrap();
        let config_now = Config::load(&config).unwrap();
        assert!(!config_now.share_wasm && config_now.circle_submitters.is_empty());
        assert!(circle_share(&config, ShareState::On).is_err());
    }

    #[test]
    fn compute_requires_explicit_module_and_artifacts() {
        assert!(Cli::try_parse_from(["plasmd", "compute", "hello.wasm"]).is_err());
        assert!(Cli::try_parse_from(["plasmd", "compute", "--artifacts", "store"]).is_err());
        assert!(Cli::try_parse_from([
            "plasmd",
            "compute",
            "hello.wasm",
            "-a",
            "store",
            "--peer",
            "remote"
        ])
        .is_err());
        let cli = Cli::try_parse_from([
            "plasmd",
            "compute",
            "hello.wasm",
            "-a",
            "store",
            "--identity",
            "node.key",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Commands::Compute { wasm_file, artifacts, identity }
            if wasm_file == Path::new("hello.wasm") && artifacts == Path::new("store")
                && identity.as_deref() == Some(Path::new("node.key")))
        );
        assert!(matches!(
            Cli::try_parse_from(["plasmd", "run", "hello.wasm", "arg"])
                .unwrap()
                .command,
            Commands::Run { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["plasmd", "execute-job", "hello.wasm", "arg"])
                .unwrap()
                .command,
            Commands::ExecuteJob { .. }
        ));
    }

    // Read signed stdin into guest memory and emit the same bytes to stdout,
    // plus a distinct stderr marker. No dependency on ignored build artifacts.
    fn stdin_module() -> Vec<u8> {
        wat::parse_str(
            r#"
            (module
              (import "wasi_snapshot_preview1" "fd_read"
                (func $read (param i32 i32 i32 i32) (result i32)))
              (import "wasi_snapshot_preview1" "fd_write"
                (func $write (param i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 32) "err\n")
              (func (export "_start")
                (i32.store (i32.const 0) (i32.const 64))
                (i32.store (i32.const 4) (i32.const 128))
                (drop (call $read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
                (i32.store (i32.const 4) (i32.load (i32.const 8)))
                (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
                (i32.store (i32.const 0) (i32.const 32))
                (i32.store (i32.const 4) (i32.const 4))
                (drop (call $write (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))))
        "#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn compute_imports_exact_cid_and_reports_verified_stdin_and_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let module_path = dir.path().join("operator.wasm");
        let module = stdin_module();
        std::fs::write(&module_path, &module).unwrap();
        let cid = BlobId::from_content(&module);
        let identity = NodeIdentity::generate();
        let pubkey = hex::encode(identity.peer_id_bytes());
        let input = b"signed input\n\0";
        let report = local_compute(&module_path, dir.path(), input.to_vec(), identity.clone())
            .await
            .unwrap();
        assert_eq!(report.module_cid, cid.as_str());
        assert_eq!(
            std::fs::read(dir.path().join(cid.relative_path())).unwrap(),
            module
        );
        assert_eq!(std::fs::read(&module_path).unwrap(), module);
        assert_eq!(report.outputs[0].data.as_ref(), input);
        assert_eq!(report.outputs[1].data.as_ref(), b"err\n");
        assert_eq!(report.receipt.job_id, report.manifest_hash);
        assert_eq!(report.receipt.worker_pubkey, pubkey);
        report.receipt.verify().unwrap();

        // Check that the CLI's verification rejects a forged, truncated,
        // reordered or wrong-job transcript, including a valid foreign signature.
        let hash = report.receipt.result.job_spec_hash;
        let result = &report.receipt.result;
        verify_local_compute(&report.receipt, result, &report.outputs, hash, &pubkey).unwrap();
        let mut changed = report.outputs.clone();
        changed[0].data = bytes::Bytes::from_static(b"changed");
        assert!(verify_local_compute(&report.receipt, result, &changed, hash, &pubkey).is_err());
        changed.swap(0, 1);
        assert!(verify_local_compute(&report.receipt, result, &changed, hash, &pubkey).is_err());
        assert!(
            verify_local_compute(&report.receipt, result, &report.outputs[..1], hash, &pubkey)
                .is_err()
        );
        assert!(
            verify_local_compute(&report.receipt, result, &report.outputs, [0; 32], &pubkey)
                .is_err()
        );
        let mut bad_signature = report.receipt.clone();
        bad_signature.signature = "00".repeat(64);
        assert!(
            verify_local_compute(&bad_signature, result, &report.outputs, hash, &pubkey).is_err()
        );
        let foreign = phase_receipt::ReceiptBuilder::new(result.clone(), hash)
            .sign_with(&NodeIdentity::generate())
            .unwrap();
        assert!(verify_local_compute(&foreign, result, &report.outputs, hash, &pubkey).is_err());
        let mut mismatch = result.clone();
        mismatch.metrics.total_duration_ms += 1;
        assert!(
            verify_local_compute(&report.receipt, &mismatch, &report.outputs, hash, &pubkey)
                .is_err()
        );
        let mut failed = result.clone();
        failed.completion = Completion::Error;
        let failed_receipt = phase_receipt::ReceiptBuilder::new(failed.clone(), hash)
            .sign_with(&identity)
            .unwrap();
        assert!(
            verify_local_compute(&failed_receipt, &failed, &report.outputs, hash, &pubkey).is_err()
        );
    }

    #[tokio::test]
    async fn compute_rejects_unavailable_oversized_and_failed_modules() {
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("module.wasm");
        let id = NodeIdentity::generate();
        assert!(local_compute(&module, dir.path(), vec![], id.clone())
            .await
            .is_err());
        assert!(local_compute(dir.path(), dir.path(), vec![], id.clone())
            .await
            .is_err());
        std::fs::File::create(&module)
            .unwrap()
            .set_len(MAX_WASM_BYTES as u64 + 1)
            .unwrap();
        assert!(local_compute(&module, dir.path(), vec![], id.clone())
            .await
            .is_err());
        std::fs::write(&module, stdin_module()).unwrap();
        assert!(local_compute(
            &module,
            dir.path(),
            vec![0; MAX_INPUT_BYTES + 1],
            id.clone()
        )
        .await
        .is_err());
        assert!(local_compute(
            &module,
            &dir.path().join("missing-store"),
            vec![],
            id.clone()
        )
        .await
        .is_err());
        assert!(!dir.path().join("missing-store").exists());
        std::fs::write(&module, b"not wasm").unwrap();
        assert!(local_compute(&module, dir.path(), vec![], id)
            .await
            .is_err());
    }

    #[test]
    fn compute_refuses_conflicting_existing_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let module_path = dir.path().join("module.wasm");
        let module = stdin_module();
        std::fs::write(&module_path, &module).unwrap();
        let cid = BlobId::from_content(&module);
        let destination = dir.path().join(cid.relative_path());
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        let corrupt = vec![0; module.len()];
        std::fs::write(&destination, &corrupt).unwrap();
        let store = ArtifactStore::new(dir.path().to_path_buf()).unwrap();
        assert!(import_local_module(&module_path, &store).is_err());
        assert_eq!(std::fs::read(destination).unwrap(), corrupt);
    }

    #[test]
    fn compute_explicit_identity_is_loaded_without_creating_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");
        assert!(local_compute_identity(Some(&path)).is_err());
        assert!(!path.exists());
        std::fs::write(&path, [0; 33]).unwrap();
        assert!(local_compute_identity(Some(&path)).is_err());
        let id = NodeIdentity::generate();
        id.save(&path).unwrap();
        assert_eq!(
            local_compute_identity(Some(&path)).unwrap().peer_id_bytes(),
            id.peer_id_bytes()
        );
    }

    fn plan(no_dht: bool, manifest_url: Option<&str>, bind: &str) -> Result<ServeDhtPlan> {
        plan_serve_dht(no_dht, manifest_url, bind, 8080, "stable", "x86_64")
    }

    #[test]
    fn signing_seed_is_exactly_32_bytes_and_outside_the_http_tree() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir(&artifacts).unwrap();
        let outside = dir.path().join("signing.key");
        let inside = artifacts.join("signing.key");
        let mut bytes = [0; 33];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        for length in [31, 32, 33] {
            std::fs::write(&outside, &bytes[..length]).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                read_signing_seed(&outside, &artifacts, None).is_ok(),
                length == 32
            );
        }
        // RFC 8410 Ed25519 PKCS#8 PEM (as written by sign-release.py / openssl) is also accepted.
        let mut pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        pkcs8.extend_from_slice(&bytes[..32]);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            BASE64.encode(&pkcs8)
        );
        let pem_path = dir.path().join("time.pem");
        std::fs::write(&pem_path, pem).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&pem_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_signing_seed(&pem_path, &artifacts, None).unwrap(),
            bytes[..32]
        );
        // World-readable keys are rejected on Unix.
        #[cfg(unix)]
        {
            std::fs::set_permissions(&pem_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_signing_seed(&pem_path, &artifacts, None).is_err());
        }
        std::fs::write(&inside, &bytes[..32]).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_signing_seed(&inside, &artifacts, None).is_err());
        std::fs::write(&outside, &bytes[..32]).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_signing_seed(&outside, &artifacts, Some(&outside)).is_err());
    }

    fn publish(url: &str, http_addr: &str) -> ServeDhtPlan {
        ServeDhtPlan::Publish {
            manifest_url: url.to_string(),
            http_addr: http_addr.to_string(),
        }
    }

    #[test]
    fn serve_dht_default_url_follows_a_reachable_bind() {
        assert_eq!(
            plan(true, None, "127.0.0.1").unwrap(),
            ServeDhtPlan::Disabled
        );
        // The default Contract A invocation binds 0.0.0.0: there is no URL to
        // publish, so nothing is published and the banner says so.
        for bind in ["0.0.0.0", "::"] {
            assert!(matches!(
                plan(false, None, bind).unwrap(),
                ServeDhtPlan::NotPublished(reason) if reason.contains(bind)
            ));
        }
        // An ephemeral HTTP port is unknown until bound: nothing to advertise.
        assert!(matches!(
            plan_serve_dht(false, None, "127.0.0.1", 0, "stable", "x86_64").unwrap(),
            ServeDhtPlan::NotPublished(reason) if reason.contains("--port 0")
        ));
        let boot = "https://boot.example.org/boot.json";
        assert_eq!(
            plan_serve_dht(false, Some(boot), "127.0.0.1", 0, "stable", "x86_64").unwrap(),
            publish(boot, "boot.example.org:443")
        );
        assert_eq!(
            plan(false, None, "127.0.0.1").unwrap(),
            publish(
                "http://127.0.0.1:8080/stable/x86_64/manifest.json",
                "127.0.0.1:8080"
            )
        );
        assert_eq!(
            plan(false, None, "::1").unwrap(),
            publish(
                "http://[::1]:8080/stable/x86_64/manifest.json",
                "[::1]:8080"
            )
        );
        assert_eq!(
            plan(false, None, "provider.lan").unwrap(),
            publish(
                "http://provider.lan:8080/stable/x86_64/manifest.json",
                "provider.lan:8080"
            )
        );
    }

    #[test]
    fn serve_dht_explicit_manifest_url_wins_and_is_checked() {
        let boot = "https://boot.example.org/stable/x86_64/boot.json";
        assert_eq!(
            plan(false, Some(boot), "0.0.0.0").unwrap(),
            publish(boot, "boot.example.org:443")
        );
        assert_eq!(
            plan(false, Some("http://10.0.2.2:9000/boot.json"), "0.0.0.0").unwrap(),
            publish("http://10.0.2.2:9000/boot.json", "10.0.2.2:9000")
        );
        for bad in [
            "boot.json",
            "ftp://boot.example.org/boot.json",
            "file:///srv/boot.json",
            "https://user:pw@boot.example.org/boot.json",
            "https://boot.example.org/boot.json#frag",
            "http://0.0.0.0:8080/boot.json",
            "http://[::]:8080/boot.json",
        ] {
            assert!(plan(false, Some(bad), "127.0.0.1").is_err(), "{bad}");
        }
        let long = format!("https://boot.example.org/{}", "a".repeat(2100));
        assert!(plan(false, Some(&long), "127.0.0.1").is_err());
    }

    #[test]
    fn serve_keeps_starting_when_the_channel_cannot_be_a_dht_key() {
        // Channels that worked for HTTP before DHT publishing existed still
        // serve; only the DHT record is skipped, with the reason shown.
        for (channel, arch) in [("Beta", "x86_64"), ("1.0", "x86_64"), ("stable", "X86")] {
            let plan = plan_serve_dht(false, None, "127.0.0.1", 8080, channel, arch).unwrap();
            assert!(matches!(plan, ServeDhtPlan::NotPublished(_)), "{plan:?}");
            assert!(require_requested_dht(&plan, false).is_ok());
            // ...but an operator who asked for DHT gets an error, not silence.
            assert!(require_requested_dht(&plan, true).is_err());
        }
        let boot = "https://boot.example.org/boot.json";
        let plan = plan_serve_dht(false, Some(boot), "0.0.0.0", 8080, "a/b", "x86_64").unwrap();
        assert!(require_requested_dht(&plan, true).is_err());
    }

    #[test]
    fn requested_dht_on_an_unadvertisable_bind_is_an_error() {
        let plan = plan(false, None, "0.0.0.0").unwrap();
        assert!(require_requested_dht(&plan, false).is_ok());
        let error = require_requested_dht(&plan, true).unwrap_err().to_string();
        assert!(error.contains("0.0.0.0"), "{error}");
        for plan in [
            ServeDhtPlan::Disabled,
            publish("https://boot.example.org/boot.json", "boot.example.org:443"),
        ] {
            assert!(require_requested_dht(&plan, true).is_ok());
        }
    }

    #[test]
    fn serve_dht_flags_require_dht() {
        for flags in [
            &["--manifest-url", "https://boot.example.org/boot.json"][..],
            &["--dht-listen", "/ip4/127.0.0.1/tcp/0"],
            &["--dht-addr-file", "addr"],
            &["--dht-identity", "node.key"],
        ] {
            let mut argv = vec!["plasmd", "serve"];
            argv.extend_from_slice(flags);
            assert!(Cli::try_parse_from(argv.clone()).is_ok(), "{flags:?}");
            argv.push("--no-dht");
            assert!(Cli::try_parse_from(argv).is_err(), "{flags:?}");
        }
        // Contract A invocations still parse unchanged.
        for argv in [
            &["plasmd", "serve"][..],
            &[
                "plasmd",
                "serve",
                "--no-dht",
                "--no-mdns",
                "-b",
                "127.0.0.1",
                "-p",
                "9000",
            ],
            &[
                "plasmd", "serve", "-a", "art", "-c", "testing", "-A", "arm64",
            ],
        ] {
            assert!(Cli::try_parse_from(argv).is_ok(), "{argv:?}");
        }
    }

    #[test]
    fn default_dht_listener_shares_the_http_interface() {
        assert_eq!(
            default_dht_listen("127.0.0.1").unwrap(),
            "/ip4/127.0.0.1/tcp/0"
        );
        // Wildcard HTTP binds require an explicit --dht-listen so --manifest-url
        // never silently exposes a wildcard DHT listener.
        assert!(default_dht_listen("0.0.0.0").is_err());
        assert!(default_dht_listen("::").is_err());
        assert_eq!(default_dht_listen("::1").unwrap(), "/ip6/::1/tcp/0");
        // A loopback host name keeps the DHT node on loopback.
        let listen: Multiaddr = default_dht_listen("localhost").unwrap().parse().unwrap();
        assert!(is_loopback_multiaddr(&listen), "{listen}");
        assert!(default_dht_listen("no-such-host.invalid").is_err());
    }

    #[test]
    fn dht_listener_must_be_tcp_on_an_ip() {
        for ok in [
            "/ip4/127.0.0.1/tcp/0",
            "/ip6/::/tcp/4001",
            "/ip4/0.0.0.0/tcp/4001",
        ] {
            validate_dht_listen(ok).unwrap();
        }
        for bad in [
            "nope",
            "/ip4/0.0.0.0/udp/0/quic-v1",
            "/dns4/provider.lan/tcp/4001",
            "/ip4/127.0.0.1/tcp/4001/ws",
            "/ip4/127.0.0.1",
        ] {
            assert!(validate_dht_listen(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dialable_addresses_list_reachable_interfaces_first() {
        let mut addrs: Vec<Multiaddr> = [
            "/ip4/127.0.0.1/tcp/1",
            "/ip4/10.0.0.5/tcp/1",
            "/ip6/::1/tcp/1",
            "/ip6/fd00::5/tcp/1",
        ]
        .iter()
        .map(|addr| addr.parse().unwrap())
        .collect();
        addrs.sort_by_key(is_loopback_multiaddr);
        let order: Vec<String> = addrs.iter().map(ToString::to_string).collect();
        assert_eq!(
            order,
            [
                "/ip4/10.0.0.5/tcp/1",
                "/ip6/fd00::5/tcp/1",
                "/ip4/127.0.0.1/tcp/1",
                "/ip6/::1/tcp/1"
            ]
        );
    }

    #[test]
    fn dht_addr_file_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("addr");
        std::fs::write(&path, "stale\n").unwrap();
        let peer = PeerId::random();
        let addrs: Vec<Multiaddr> = vec![
            format!("/ip4/127.0.0.1/tcp/4001/p2p/{peer}")
                .parse()
                .unwrap(),
            format!("/ip6/::1/tcp/4001/p2p/{peer}").parse().unwrap(),
        ];
        write_dht_addr_file(&path, &addrs).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n{}\n", addrs[0], addrs[1])
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn serve_dht_node_rejects_bad_peers_and_reports_dialable_addresses() {
        for bad in [
            "nope",
            "/ip4/127.0.0.1/tcp/4001",
            "/dns4/x.example/tcp/1/p2p/12D3KooW",
            "/ip4/127.0.0.1/udp/4001/quic-v1/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN",
        ] {
            assert!(
                start_serve_dht_node("/ip4/127.0.0.1/tcp/0", &[bad.to_string()], None, None, false)
                    .await
                    .is_err(),
                "{bad}"
            );
        }
        for listen in ["not-a-multiaddr", "/ip4/127.0.0.1/udp/0/quic-v1"] {
            assert!(
                start_serve_dht_node(listen, &[], None, None, false)
                    .await
                    .is_err(),
                "{listen}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        // An identity inside the served --artifacts tree must be refused.
        let inside_artifacts = artifacts.join("dht.key");
        assert!(start_serve_dht_node(
            "/ip4/127.0.0.1/tcp/0",
            &[],
            Some(&inside_artifacts),
            Some(&artifacts),
            false,
        )
        .await
        .is_err());
        assert!(!inside_artifacts.exists());

        let key = dir.path().join("dht.key");
        let node = start_serve_dht_node(
            "/ip4/127.0.0.1/tcp/0",
            &[],
            Some(&key),
            Some(&artifacts),
            false,
        )
        .await
        .unwrap();
        let peer = *node.discovery.local_peer_id();
        assert!(node.discovery.mdns_enabled());
        assert!(!node.dialable.is_empty());
        for addr in &node.dialable {
            assert!(matches!(addr.iter().next(), Some(Protocol::Ip4(ip)) if ip.is_loopback()));
            assert_eq!(addr.iter().last(), Some(Protocol::P2p(peer)));
        }
        // The identity file gives the node a stable peer ID across restarts,
        // and `--no-mdns` disables libp2p mDNS on the DHT node.
        node.discovery.shutdown().await;
        let again = start_serve_dht_node(
            "/ip4/127.0.0.1/tcp/0",
            &[],
            Some(&key),
            Some(&artifacts),
            true,
        )
        .await
        .unwrap();
        assert_eq!(*again.discovery.local_peer_id(), peer);
        assert!(!again.discovery.mdns_enabled());
        again.discovery.shutdown().await;
    }

    #[cfg(unix)]
    #[test]
    fn write_dht_addr_file_ignores_predictable_tmp_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "untouched").unwrap();
        let target = dir.path().join("dht.addrs");
        let predictable_tmp = dir.path().join("dht.addrs.tmp");
        std::os::unix::fs::symlink(&victim, &predictable_tmp).unwrap();

        let addr: Multiaddr =
            "/ip4/127.0.0.1/tcp/4001/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN"
                .parse()
                .unwrap();
        write_dht_addr_file(&target, std::slice::from_ref(&addr)).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("{addr}\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn dht_identity_rejects_symlink_and_preserves_parent_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let key = dir.path().join("dht.key");
        let _ = load_or_create_serve_dht_identity(&key, None).unwrap();
        let parent_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o755);

        let link = dir.path().join("link.key");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        assert!(load_or_create_serve_dht_identity(&link, None).is_err());

        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create_serve_dht_identity(&key, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn compute_refuses_symlinked_artifact_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let module_path = dir.path().join("module.wasm");
        std::fs::write(&module_path, stdin_module()).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("blobs")).unwrap();
        let store = ArtifactStore::new(dir.path().to_path_buf()).unwrap();
        assert!(import_local_module(&module_path, &store).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
