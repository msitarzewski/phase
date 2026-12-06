use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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
    provider::{ProviderConfig, ProviderServer},
    wasm::runtime::{Wasm3Runtime, MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, MAX_WASM_BYTES},
    worker::{WasmtimeWorker, WorkerSecurityConfig},
};

// Persistent Ed25519 node identity (phase-identity crate, M3 of phase-core).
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

        /// Disable mDNS advertisement
        #[arg(long)]
        no_mdns: bool,
    },
    /// Provider management commands
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },
    /// Show version information
    Version,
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

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let quiet = matches!(&cli.command, Commands::Run { quiet: true, .. });
    let filter = if quiet {
        tracing_subscriber::EnvFilter::new("off")
    } else {
        tracing_subscriber::EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into())
    };
    // Keep stdout reserved for the guest's exact output or the CLI's JSON.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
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
        } => {
            // Build provider config
            let config = ProviderConfig {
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
            println!(
                "║ DHT:      {:<34} ║",
                if no_dht { "disabled" } else { "enabled" }
            );
            println!(
                "║ mDNS:     {:<34} ║",
                if no_mdns { "disabled" } else { "enabled" }
            );
            println!("╚══════════════════════════════════════════════╝");
            println!();

            // Create and run server
            let server = ProviderServer::new(config);
            server.run().await?;

            Ok(())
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
