//! Phase Discover - Boot-time manifest discovery via libp2p DHT
//!
//! A minimal Kademlia client for Phase Boot. It asks the bootstrap peers for
//! the record under `/phase/<channel>/<arch>/manifest`, validates what comes
//! back and prints one manifest URL. The record is only a pointer: the boot
//! client must still verify the signed manifest it fetches from that URL.
//!
//! Usage:
//!   phase-discover --arch x86_64 --channel stable --bootstrap /ip4/203.0.113.7/tcp/4001/p2p/12D3Koo...
//!   PHASE_BOOTSTRAP_PEERS=/ip4/10.0.2.2/tcp/4001/p2p/12D3Koo... phase-discover --local-provider --quiet
//!
//! URL policy matches `phase-fetch`: by default (Internet mode) only
//! `https://` URLs are accepted. `--local-provider` also accepts `http://`,
//! but only for loopback, `localhost`, RFC 1918 IPv4 or IPv6 unique-local
//! hosts, and then rejects every other host, HTTPS included.
//!
//! Exit status: 0 when a valid URL was printed, 1 when none was found before
//! the timeout (including when every record found was rejected), 2 for
//! invalid arguments or no bootstrap peers.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::Utc;
use clap::{Parser, ValueEnum};
use ed25519_dalek::{Signature, VerifyingKey};
use futures::StreamExt;
use libp2p::{
    core::{
        transport::{DialOpts, ListenerId, TransportError, TransportEvent},
        upgrade::Version,
        Transport,
    },
    kad::{self, store::MemoryStore, GetRecordOk, Mode, QueryId, QueryResult, RecordKey},
    multiaddr::Protocol,
    noise,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId, Swarm,
};
use phase_artifact_server::{
    canonical_arch, decode_manifest_record, validate_dht_label, DiscoveredManifest, ManifestRecord,
};
use reqwest::Url;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::ExitCode;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};
use tracing_subscriber::FmtSubscriber;

/// Environment fallback for `--bootstrap`: multiaddrs separated by commas or
/// whitespace. Used only when no `--bootstrap` flag is given.
const BOOTSTRAP_ENV: &str = "PHASE_BOOTSTRAP_PEERS";

const EXIT_NOT_FOUND: u8 = 1;
const EXIT_USAGE: u8 = 2;

/// Upper bound on one Kademlia lookup, so a stalled lookup is retried well
/// inside a longer overall `--timeout`.
const MAX_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_BACKOFF_MIN: Duration = Duration::from_millis(500);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(4);
/// Distinct rejection reasons kept for the final error message.
const MAX_REPORTED_REJECTIONS: usize = 8;

/// Phase Discover - Boot-time manifest discovery
#[derive(Parser, Debug)]
#[command(name = "phase-discover")]
#[command(about = "Discover Phase boot manifests via libp2p DHT")]
#[command(version)]
struct Args {
    /// Target architecture (x86_64, arm64; aarch64 is treated as arm64)
    #[arg(short, long, default_value = "x86_64")]
    arch: String,

    /// Update channel (stable, testing)
    #[arg(short, long, default_value = "stable")]
    channel: String,

    /// Use ephemeral identity (Private Mode). Every run currently uses a
    /// fresh identity; the flag only states that intent in the log.
    #[arg(long)]
    ephemeral: bool,

    /// Bootstrap peer as /ip4|ip6/<addr>/tcp/<port>/p2p/<peer-id>. Repeatable.
    /// Without this flag, PHASE_BOOTSTRAP_PEERS (comma or space separated) is used.
    #[arg(short, long, value_name = "MULTIADDR")]
    bootstrap: Vec<String>,

    /// Local mode: accept http:// and https:// manifest URLs, but only on
    /// loopback, localhost or private LAN hosts. Without it only https:// is accepted.
    #[arg(long)]
    local_provider: bool,

    /// Require a fresh, signed JSON pointer from the pinned publisher.
    #[arg(long, requires = "publisher_key")]
    require_signed_dht: bool,

    /// Ed25519 publisher key (raw, SPKI DER or PEM). Implies --require-signed-dht.
    #[arg(long, value_name = "PATH")]
    publisher_key: Option<PathBuf>,

    /// Reject signed pointers without at least this generation.
    #[arg(long, requires = "publisher_key")]
    min_generation: Option<u64>,

    /// Internet only. On DHT timeout return the first HTTPS URL for independent verification.
    #[arg(long, value_name = "URL", conflicts_with = "local_provider")]
    https_fallback: Vec<String>,

    /// Discovery timeout in seconds
    #[arg(short, long, default_value = "30", value_parser = clap::value_parser!(u64).range(1..=3600))]
    timeout: u64,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    format: Format,

    /// Quiet mode: print only the manifest URL; errors are one line on stderr
    #[arg(short, long)]
    quiet: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Text,
    Json,
}

/// Which manifest URLs a discovery result may point at. Mirrors
/// `phase-fetch`'s `provider_url`, so a URL printed here is one `phase-fetch`
/// accepts with the same `--local-provider` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlPolicy {
    /// HTTPS only, any host.
    Internet,
    /// HTTP or HTTPS, loopback or private LAN hosts only.
    Local,
}

/// Validated discovery request.
#[derive(Debug, Clone)]
struct DiscoverConfig {
    channel: String,
    /// Canonical architecture (see [`canonical_arch`]).
    arch: String,
    bootstrap: Vec<(PeerId, Multiaddr)>,
    policy: UrlPolicy,
    publisher_key: Option<VerifyingKey>,
    min_generation: Option<u64>,
    fallback: Option<String>,
    timeout: Duration,
    ephemeral: bool,
    log: bool,
}

/// Combined network behaviour for discovery
#[derive(NetworkBehaviour)]
struct DiscoverBehaviour {
    kademlia: kad::Behaviour<MemoryStore>,
}

/// A validated manifest pointer.
#[derive(Debug)]
struct Found {
    manifest: DiscoveredManifest,
    fallback: bool,
    source_peer: Option<PeerId>,
    local_peer: PeerId,
}

#[derive(Debug)]
enum DiscoverError {
    Setup(anyhow::Error),
    Timeout { secs: u64, rejected: Vec<String> },
}

impl std::fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Setup(error) => write!(f, "{error:#}"),
            Self::Timeout { secs, rejected } => f.write_str(&timeout_message(*secs, rejected)),
        }
    }
}

fn timeout_message(secs: u64, rejected: &[String]) -> String {
    if rejected.is_empty() {
        format!("no manifest record found within {secs}s")
    } else {
        format!(
            "no valid manifest record within {secs}s; rejected: {}",
            rejected.join("; ")
        )
    }
}

/// Manifest discovery result (`--format json`)
#[derive(Debug, serde::Serialize)]
struct DiscoveryResult<'a> {
    key: String,
    manifest_url: &'a str,
    /// This discovery session's own peer ID.
    peer_id: String,
    provider_count: usize,
    /// Peer that returned the record.
    source_peer: Option<String>,
    /// `manifest_record` (JSON) or `plain_url` (legacy).
    record_format: &'static str,
    channel: &'a str,
    arch: &'a str,
    local_provider: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();

    // Logs go to stderr; stdout carries only the result.
    if !args.quiet {
        let subscriber = FmtSubscriber::builder()
            .with_env_filter("phase_discover=info")
            .with_target(false)
            .with_writer(std::io::stderr)
            .compact()
            .finish();
        if let Err(error) = tracing::subscriber::set_global_default(subscriber) {
            eprintln!("phase-discover: logging setup failed: {error}");
        }
    }

    let env_bootstrap = std::env::var(BOOTSTRAP_ENV).ok();
    let config = match DiscoverConfig::from_args(&args, env_bootstrap.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("phase-discover: {error:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if config.bootstrap.is_empty() {
        if let Some(url) = &config.fallback {
            let found = Found {
                manifest: DiscoveredManifest::PlainUrl(url.clone()),
                source_peer: None,
                local_peer: PeerId::random(),
                fallback: true,
            };
            return match print_found(&args, &config, &found) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("phase-discover: {error:#}");
                    ExitCode::from(EXIT_NOT_FOUND)
                }
            };
        }
        eprintln!(
            "phase-discover: no bootstrap peers; pass --bootstrap <multiaddr> or set {BOOTSTRAP_ENV}"
        );
        return ExitCode::from(EXIT_USAGE);
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("phase-discover: tokio runtime: {error}");
            return ExitCode::from(EXIT_NOT_FOUND);
        }
    };

    match runtime.block_on(discover(&config)) {
        Ok(found) => match print_found(&args, &config, &found) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("phase-discover: {error:#}");
                ExitCode::from(EXIT_NOT_FOUND)
            }
        },
        Err(error) => {
            eprintln!("phase-discover: {error}");
            ExitCode::from(EXIT_NOT_FOUND)
        }
    }
}

fn print_found(args: &Args, config: &DiscoverConfig, found: &Found) -> anyhow::Result<()> {
    let url = found.manifest.manifest_url();
    match args.format {
        Format::Json => {
            let result = DiscoveryResult {
                key: manifest_key_string(&config.channel, &config.arch),
                manifest_url: url,
                peer_id: found.local_peer.to_string(),
                provider_count: usize::from(!found.fallback),
                source_peer: found.source_peer.map(|peer| peer.to_string()),
                record_format: if found.fallback {
                    "https_fallback"
                } else {
                    found.manifest.format_name()
                },
                channel: &config.channel,
                arch: &config.arch,
                local_provider: config.policy == UrlPolicy::Local,
            };
            println!("{}", serde_json::to_string(&result)?);
        }
        Format::Text if args.quiet => println!("{url}"),
        Format::Text => {
            info!("Found manifest ({})", found.manifest.format_name());
            println!("MANIFEST_URL={url}");
        }
    }
    Ok(())
}

impl DiscoverConfig {
    fn from_args(args: &Args, env_bootstrap: Option<&str>) -> anyhow::Result<Self> {
        validate_dht_label("channel", &args.channel)?;
        validate_dht_label("arch", &args.arch)?;
        let raw: Vec<String> = if args.bootstrap.is_empty() {
            split_bootstrap_list(env_bootstrap.unwrap_or_default())
        } else {
            args.bootstrap.clone()
        };
        let policy = if args.local_provider {
            UrlPolicy::Local
        } else {
            UrlPolicy::Internet
        };
        let publisher_key = args
            .publisher_key
            .as_ref()
            .map(|path| parse_publisher_key(&std::fs::read(path)?))
            .transpose()?;
        for value in &args.https_fallback {
            validate_fallback(value)?;
        }
        let bootstrap = raw
            .iter()
            .map(|addr| parse_bootstrap(addr, policy))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            channel: args.channel.clone(),
            arch: canonical_arch(&args.arch).to_string(),
            bootstrap,
            policy,
            publisher_key,
            min_generation: args.min_generation,
            fallback: args.https_fallback.first().cloned(),
            timeout: Duration::from_secs(args.timeout),
            ephemeral: args.ephemeral,
            log: !args.quiet,
        })
    }
}

// RFC 8410 SubjectPublicKeyInfo for Ed25519 has a fixed algorithm identifier
// without parameters and a 32-byte BIT STRING with no unused bits.
const ED25519_SPKI: &[u8] = &[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0];

fn parse_publisher_key(bytes: &[u8]) -> anyhow::Result<VerifyingKey> {
    let der;
    let raw = if bytes.len() == 32 {
        bytes
    } else {
        let spki = if bytes.starts_with(b"-----BEGIN") {
            let body = std::str::from_utf8(bytes)?
                .trim()
                .strip_prefix("-----BEGIN PUBLIC KEY-----")
                .and_then(|s| s.strip_suffix("-----END PUBLIC KEY-----"))
                .ok_or_else(|| anyhow::anyhow!("Invalid public key PEM"))?;
            der = BASE64.decode(body.split_ascii_whitespace().collect::<String>())?;
            &der[..]
        } else {
            bytes
        };
        spki.strip_prefix(ED25519_SPKI)
            .ok_or_else(|| anyhow::anyhow!("Expected Ed25519 SPKI"))?
    };
    let key = VerifyingKey::from_bytes(raw.try_into()?)?;
    anyhow::ensure!(!key.is_weak(), "Weak Ed25519 publisher key");
    Ok(key)
}

fn validate_fallback(value: &str) -> anyhow::Result<()> {
    let authority = value
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    anyhow::ensure!(
        value.len() <= phase_artifact_server::dht::MAX_MANIFEST_URL_BYTES
            && !authority.is_empty()
            && !authority.contains('@')
            && !value.contains(['\\', '#'])
            && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "Invalid HTTPS fallback URL"
    );
    let url = check_manifest_url(value, UrlPolicy::Internet).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        url.host().is_some() && url.port() != Some(0),
        "Invalid fallback authority"
    );
    Ok(())
}

fn split_bootstrap_list(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

/// True iff `addr` starts with a literal loopback/RFC1918/ULA IP address and
/// uses no DNS protocols (so it can never dial a public Internet host).
fn is_local_multiaddr(addr: &Multiaddr) -> bool {
    let mut protocols = addr.iter();
    let Some(first) = protocols.next() else {
        return false;
    };
    let ip = match first {
        Protocol::Ip4(ip) => IpAddr::V4(ip),
        Protocol::Ip6(ip) => IpAddr::V6(ip),
        _ => return false,
    };
    if !is_local_ip(ip) {
        return false;
    }
    !protocols.any(|p| {
        matches!(
            p,
            Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_)
        )
    })
}

/// Parse a dialable bootstrap peer. Only TCP over a literal IP address is
/// supported, because this client has no DNS or QUIC transport; anything
/// else is refused here rather than failing silently at dial time.
/// In `--local-provider` mode, only loopback, RFC 1918 IPv4, or IPv6 ULA
/// peers are accepted so local discovery can never contact public networks.
fn parse_bootstrap(raw: &str, policy: UrlPolicy) -> anyhow::Result<(PeerId, Multiaddr)> {
    let addr: Multiaddr = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid bootstrap multiaddr"))?;
    let mut protocols = addr.iter();
    anyhow::ensure!(
        matches!(protocols.next(), Some(Protocol::Ip4(_) | Protocol::Ip6(_))),
        "bootstrap multiaddr must start with /ip4 or /ip6"
    );
    anyhow::ensure!(
        matches!(protocols.next(), Some(Protocol::Tcp(_))),
        "bootstrap multiaddr must use /tcp"
    );
    let peer = match (protocols.next(), protocols.next()) {
        (Some(Protocol::P2p(peer)), None) => peer,
        _ => anyhow::bail!("bootstrap multiaddr must end with /p2p/<peer-id>"),
    };
    if policy == UrlPolicy::Local {
        anyhow::ensure!(
            is_local_multiaddr(&addr),
            "--local-provider requires loopback or private LAN bootstrap peers"
        );
    }
    Ok((peer, addr))
}

/// Transport wrapper that blocks any outbound dial to non-local addresses
/// before a TCP socket is opened, preventing Kademlia referrals from leaking
/// traffic to public networks in `--local-provider` mode.
struct LocalOnlyTransport<T> {
    inner: T,
    local_only: bool,
}

impl<T: Transport + Unpin> Transport for LocalOnlyTransport<T> {
    type Output = T::Output;
    type Error = T::Error;
    type ListenerUpgrade = T::ListenerUpgrade;
    type Dial = T::Dial;

    fn listen_on(
        &mut self,
        id: ListenerId,
        addr: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        self.inner.listen_on(id, addr)
    }

    fn remove_listener(&mut self, id: ListenerId) -> bool {
        self.inner.remove_listener(id)
    }

    fn dial(
        &mut self,
        addr: Multiaddr,
        opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        if self.local_only && !is_local_multiaddr(&addr) {
            return Err(TransportError::MultiaddrNotSupported(addr));
        }
        self.inner.dial(addr, opts)
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Pin::new(&mut self.inner).poll(cx)
    }
}

/// Check a manifest URL against the transport policy (same rules as
/// `phase-fetch`'s `provider_url`).
fn check_manifest_url(value: &str, policy: UrlPolicy) -> Result<Url, String> {
    let url = Url::parse(value).map_err(|error| format!("invalid manifest URL: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("manifest URL must not carry credentials".to_string());
    }
    let local = policy == UrlPolicy::Local;
    if !(url.scheme() == "https" || (local && url.scheme() == "http")) {
        return Err(if local {
            "manifest URL must be http:// or https://".to_string()
        } else {
            "manifest URL must be https:// (http:// requires --local-provider)".to_string()
        });
    }
    if local {
        let host = url.host_str().ok_or("manifest URL has no host")?;
        let allowed = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(ip) => is_local_ip(ip),
            Err(_) => host == "localhost",
        };
        if !allowed {
            return Err(
                "--local-provider accepts only loopback or private LAN manifest hosts".to_string(),
            );
        }
    }
    Ok(url)
}

/// Decode one DHT value and apply the URL policy.
fn accept_record(
    value: &[u8],
    config: &DiscoverConfig,
    now: chrono::DateTime<Utc>,
) -> Result<DiscoveredManifest, String> {
    let manifest = decode_manifest_record(value, &config.channel, &config.arch, now)
        .map_err(|rejection| rejection.to_string())?;
    if let Some(key) = &config.publisher_key {
        let DiscoveredManifest::Record(record) = &manifest else {
            return Err("Unsigned plain URL".into());
        };
        phase_artifact_server::verify_manifest_record_signature(
            record,
            key.as_bytes(),
            |message, encoded| {
                let signature = Signature::from_slice(&BASE64.decode(encoded)?)?;
                key.verify_strict(message, &signature)?;
                Ok(())
            },
        )
        .map_err(|_| "Invalid or missing DHT publisher signature")?;
        if config
            .min_generation
            .is_some_and(|floor| record.min_generation.is_none_or(|g| g < floor))
        {
            return Err("DHT generation below minimum".into());
        }
    }
    check_manifest_url(manifest.manifest_url(), config.policy)?;
    Ok(manifest)
}

fn manifest_key_string(channel: &str, arch: &str) -> String {
    String::from_utf8_lossy(ManifestRecord::dht_key(channel, arch).as_ref()).into_owned()
}

fn build_swarm(
    query_timeout: Duration,
    policy: UrlPolicy,
) -> anyhow::Result<Swarm<DiscoverBehaviour>> {
    let local_key = libp2p::identity::Keypair::generate_ed25519();
    let local_only = policy == UrlPolicy::Local;
    let noise_cfg = noise::Config::new(&local_key)?;
    let swarm = libp2p::SwarmBuilder::with_existing_identity(local_key)
        .with_tokio()
        .with_other_transport(|_| {
            let inner = tcp::tokio::Transport::new(tcp::Config::default())
                .upgrade(Version::V1)
                .authenticate(noise_cfg)
                .multiplex(yamux::Config::default())
                .boxed();
            LocalOnlyTransport { inner, local_only }
        })?
        .with_behaviour(|key| {
            let peer_id = PeerId::from(key.public());
            let mut config = kad::Config::new(kad::PROTOCOL_NAME);
            config
                .set_query_timeout(query_timeout)
                .set_periodic_bootstrap_interval(None)
                .set_caching(kad::Caching::Disabled);
            let mut kademlia =
                kad::Behaviour::with_config(peer_id, MemoryStore::new(peer_id), config);
            // A client only asks: it serves no records and needs no listener.
            kademlia.set_mode(Some(Mode::Client));
            DiscoverBehaviour { kademlia }
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
        .build();
    Ok(swarm)
}

/// Re-seed the bootstrap routes (a failed dial removes them) and start a
/// lookup for the manifest key.
fn start_lookup(
    swarm: &mut Swarm<DiscoverBehaviour>,
    config: &DiscoverConfig,
    key: &RecordKey,
) -> QueryId {
    let kademlia = &mut swarm.behaviour_mut().kademlia;
    for (peer, addr) in &config.bootstrap {
        kademlia.add_address(peer, addr.clone());
    }
    kademlia.get_record(key.clone())
}

/// Resolve at `at`, or never.
async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Look up the manifest record until a valid one arrives or the timeout
/// expires. The deadline is its own timer, so it fires even when the swarm
/// produces no events at all (for example a peer that never answers).
async fn discover(config: &DiscoverConfig) -> Result<Found, DiscoverError> {
    let deadline = Instant::now() + config.timeout;
    let mut swarm = build_swarm(config.timeout.min(MAX_QUERY_TIMEOUT), config.policy)
        .map_err(DiscoverError::Setup)?;
    let local_peer = *swarm.local_peer_id();
    let key = ManifestRecord::dht_key(&config.channel, &config.arch);

    if config.log {
        if config.ephemeral {
            info!("Using ephemeral identity (Private Mode)");
        } else {
            info!("Using a fresh session identity");
        }
        info!(
            "Looking up {} ({} mode)",
            manifest_key_string(&config.channel, &config.arch),
            match config.policy {
                UrlPolicy::Internet => "Internet, https only",
                UrlPolicy::Local => "local provider",
            }
        );
        info!("Using {} bootstrap routes", config.bootstrap.len());
    }

    let mut query = Some(start_lookup(&mut swarm, config, &key));
    if config.policy != UrlPolicy::Local {
        let _ = swarm.behaviour_mut().kademlia.bootstrap();
    }
    let mut retry_at: Option<Instant> = None;
    let mut backoff = RETRY_BACKOFF_MIN;
    let mut rejected: Vec<String> = Vec::new();

    let timeout = tokio::time::sleep_until(deadline);
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            biased;
            () = &mut timeout => {
                if let (UrlPolicy::Internet, Some(url)) = (config.policy, &config.fallback) {
                    return Ok(Found {
                        manifest: DiscoveredManifest::PlainUrl(url.clone()),
                        fallback: true,
                        source_peer: None,
                        local_peer,
                    });
                }
                return Err(DiscoverError::Timeout {
                    secs: config.timeout.as_secs(),
                    rejected,
                });
            }
            () = wait_until(retry_at) => {
                retry_at = None;
                query = Some(start_lookup(&mut swarm, config, &key));
            }
            event = swarm.select_next_some() => {
                let event = match event {
                    SwarmEvent::Behaviour(DiscoverBehaviourEvent::Kademlia(event)) => event,
                    other => {
                        if config.log {
                            log_swarm_event(&other);
                        }
                        continue;
                    }
                };
                let kad::Event::OutboundQueryProgressed { id, result, step, .. } = event else {
                    continue;
                };
                if Some(id) != query {
                    continue;
                }
                let finished = step.last || matches!(result, QueryResult::GetRecord(Err(_)));
                match result {
                    QueryResult::GetRecord(Ok(GetRecordOk::FoundRecord(found))) => {
                        if found.record.key != key {
                            let reason = "record key mismatch".to_string();
                            if config.log {
                                warn!("Rejected manifest record: {reason}");
                            }
                            if !rejected.contains(&reason)
                                && rejected.len() < MAX_REPORTED_REJECTIONS
                            {
                                rejected.push(reason);
                            }
                        } else {
                            match accept_record(&found.record.value, config, Utc::now()) {
                                Ok(manifest) => {
                                    return Ok(Found {
                                        manifest,
                                        fallback: false,
                                        source_peer: found.peer,
                                        local_peer,
                                    });
                                }
                                Err(reason) => {
                                    if config.log {
                                        warn!("Rejected manifest record: {reason}");
                                    }
                                    if !rejected.contains(&reason)
                                        && rejected.len() < MAX_REPORTED_REJECTIONS
                                    {
                                        rejected.push(reason);
                                    }
                                }
                            }
                        }
                    }
                    QueryResult::GetRecord(Err(error)) if config.log => {
                        warn!(
                            "DHT lookup did not return a record ({})",
                            describe_get_record_error(&error)
                        );
                    }
                    _ => {}
                }
                if finished {
                    query = None;
                    retry_at = Some((Instant::now() + backoff).min(deadline));
                    backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
                }
            }
        }
    }
}

fn describe_get_record_error(error: &kad::GetRecordError) -> &'static str {
    match error {
        kad::GetRecordError::NotFound { .. } => "not found",
        kad::GetRecordError::Timeout { .. } => "timeout",
    }
}

fn log_swarm_event(event: &SwarmEvent<DiscoverBehaviourEvent>) {
    match event {
        SwarmEvent::ConnectionEstablished { .. } => info!("Connected to discovery peer"),
        SwarmEvent::OutgoingConnectionError { .. } => warn!("Discovery dial failed"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phase_artifact_server::dht::MAX_RECORD_CLOCK_SKEW_SECS;
    use phase_artifact_server::DEFAULT_MANIFEST_TTL;

    fn peer() -> String {
        PeerId::random().to_string()
    }

    fn args(extra: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("phase-discover").chain(extra.iter().copied()))
            .unwrap()
    }

    fn config(policy: UrlPolicy) -> DiscoverConfig {
        DiscoverConfig {
            channel: "stable".to_string(),
            arch: "x86_64".to_string(),
            bootstrap: Vec::new(),
            policy,
            publisher_key: None,
            min_generation: None,
            fallback: None,
            timeout: Duration::from_secs(1),
            ephemeral: true,
            log: false,
        }
    }

    fn json_record(channel: &str, arch: &str, url: &str) -> Vec<u8> {
        ManifestRecord::for_manifest_url(
            channel.to_string(),
            arch.to_string(),
            url.to_string(),
            "unused:0".to_string(),
            "0.1.0".to_string(),
        )
        .to_bytes()
        .unwrap()
    }

    #[test]
    fn signed_pointers_bind_publisher_url_generation_and_expiry() {
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&rand::random());
        let public = key.verifying_key();
        let mut cfg = config(UrlPolicy::Internet);
        cfg.publisher_key = Some(public);
        cfg.min_generation = Some(3);
        let url = "https://boot.example.org/boot.json";
        let unsigned = json_record("stable", "x86_64", url);
        let now = Utc::now();
        assert!(accept_record(url.as_bytes(), &cfg, now).is_err());
        assert!(accept_record(&unsigned, &cfg, now).is_err());
        let mut record = ManifestRecord::from_bytes(&unsigned).unwrap();
        let sign = |r: &mut ManifestRecord| {
            phase_artifact_server::sign_manifest_record(r, public.as_bytes(), |bytes| {
                BASE64.encode(key.sign(bytes).to_bytes())
            })
            .unwrap();
        };
        sign(&mut record);
        assert!(accept_record(&record.to_bytes().unwrap(), &cfg, now).is_err());
        record.min_generation = Some(3);
        sign(&mut record);
        let bytes = record.to_bytes().unwrap();
        assert_eq!(
            accept_record(&bytes, &cfg, now).unwrap().manifest_url(),
            url
        );
        assert!(accept_record(&bytes, &cfg, now + chrono::Duration::hours(1)).is_err());
        cfg.min_generation = Some(4);
        assert!(accept_record(&bytes, &cfg, now).is_err());
        cfg.min_generation = None;
        record.manifest_url.push_str("/changed");
        assert!(accept_record(&record.to_bytes().unwrap(), &cfg, now).is_err());
        cfg.publisher_key = Some(SigningKey::from_bytes(&rand::random()).verifying_key());
        assert!(accept_record(&bytes, &cfg, now).is_err());
    }

    #[test]
    fn publisher_keys_accept_raw_der_pem_and_reject_weak_or_wrong_algorithm() {
        let public = ed25519_dalek::SigningKey::from_bytes(&rand::random()).verifying_key();
        let mut der = [ED25519_SPKI, public.as_bytes()].concat();
        let pem = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            BASE64.encode(&der)
        );
        for bytes in [public.as_bytes().as_slice(), &der, pem.as_bytes()] {
            assert_eq!(parse_publisher_key(bytes).unwrap(), public);
        }
        der[8] ^= 1;
        assert!(parse_publisher_key(&der).is_err());
        assert!(parse_publisher_key(&[0; 32]).is_err());
        assert!(Args::try_parse_from(["phase-discover", "--require-signed-dht"]).is_err());
    }

    #[test]
    fn fallback_validates_every_url_and_never_combines_with_local_mode() {
        let ok = "https://boot.example.org/boot.json";
        let parsed = args(&[
            "--https-fallback",
            ok,
            "--https-fallback",
            "https://other.example.org/",
        ]);
        assert_eq!(
            DiscoverConfig::from_args(&parsed, None)
                .unwrap()
                .fallback
                .as_deref(),
            Some(ok)
        );
        assert!(Args::try_parse_from([
            "phase-discover",
            "--local-provider",
            "--https-fallback",
            ok
        ])
        .is_err());
        for bad in [
            "http://boot.example.org/",
            "https:boot.example.org",
            "https:///boot.example.org",
            "https://@boot.example.org",
            "https://user@boot.example.org",
            "https://a\nb.example.org/",
            "https://boot.example.org/a b",
            "https://boot.example.org:0",
            "https://boot.example.org/#x",
        ] {
            let parsed = args(&["--https-fallback", ok, "--https-fallback", bad]);
            assert!(DiscoverConfig::from_args(&parsed, None).is_err());
        }
    }

    /// Same vectors as `phase_fetch::tests::https_is_default_and_lan_is_explicit`,
    /// so discovery never hands phase-fetch a URL it would refuse.
    #[test]
    fn url_policy_matches_phase_fetch() {
        let internet = UrlPolicy::Internet;
        let local = UrlPolicy::Local;
        assert!(check_manifest_url("https://example.org/linux", internet).is_ok());
        for url in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://[::1]",
            "http://10.0.2.2",
            "http://172.31.255.2",
            "http://192.168.1.2",
            "http://[fd00::1]",
        ] {
            assert!(check_manifest_url(url, internet).is_err(), "{url}");
            assert!(check_manifest_url(url, local).is_ok(), "{url}");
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
            "not a url",
        ] {
            assert!(check_manifest_url(url, internet).is_err(), "{url}");
            assert!(check_manifest_url(url, local).is_err(), "{url}");
        }
        assert!(check_manifest_url("https://example.org", local).is_err());
        assert!(check_manifest_url("https://user:pw@example.org", internet).is_err());
    }

    #[test]
    fn internet_mode_requires_https_for_both_record_formats() {
        let now = Utc::now();
        let http = "http://127.0.0.1:8080/stable/x86_64/manifest.json";
        let https = "https://boot.example.org/stable/x86_64/boot.json";
        let internet = config(UrlPolicy::Internet);
        let local = config(UrlPolicy::Local);

        let record = json_record("stable", "x86_64", http);
        let reason = accept_record(&record, &internet, now).unwrap_err();
        assert!(reason.contains("https"), "{reason}");
        assert_eq!(
            accept_record(&record, &local, now).unwrap().manifest_url(),
            http
        );
        assert!(accept_record(http.as_bytes(), &internet, now).is_err());
        assert!(accept_record(http.as_bytes(), &local, now).is_ok());

        let record = json_record("stable", "x86_64", https);
        let found = accept_record(&record, &internet, now).unwrap();
        assert_eq!(found.manifest_url(), https);
        assert_eq!(found.format_name(), "manifest_record");
        let plain = accept_record(https.as_bytes(), &internet, now).unwrap();
        assert_eq!(plain.format_name(), "plain_url");
        // A record cannot pull a local-mode boot out to the Internet.
        assert!(accept_record(&record, &local, now).is_err());
    }

    #[test]
    fn rejects_mismatched_malformed_and_stale_records() {
        let now = Utc::now();
        let url = "https://boot.example.org/boot.json";
        let internet = config(UrlPolicy::Internet);
        for value in [
            json_record("testing", "x86_64", url),
            json_record("stable", "arm64", url),
            json_record("stable", "x86_64", "https://boot.example.org/a b"),
            json_record("stable", "x86_64", "https//boot.example.org"),
            b"{\"channel\":\"stable\"}".to_vec(),
            b"ftp://boot.example.org/boot.json".to_vec(),
            Vec::new(),
        ] {
            assert!(
                accept_record(&value, &internet, now).is_err(),
                "{}",
                String::from_utf8_lossy(&value)
            );
        }
        let later = now
            + chrono::Duration::seconds(
                (DEFAULT_MANIFEST_TTL + MAX_RECORD_CLOCK_SKEW_SECS) as i64 + 60,
            );
        let reason =
            accept_record(&json_record("stable", "x86_64", url), &internet, later).unwrap_err();
        assert!(reason.contains("expired"), "{reason}");
    }

    #[test]
    fn bootstrap_flags_override_the_environment() {
        let (a, b) = (peer(), peer());
        let flag = format!("/ip4/127.0.0.1/tcp/4001/p2p/{a}");
        let env = format!("/ip4/10.0.2.2/tcp/4001/p2p/{b}, /ip6/::1/tcp/4002/p2p/{a}\n");

        let parsed = DiscoverConfig::from_args(&args(&["-b", &flag]), Some(env.as_str())).unwrap();
        assert_eq!(parsed.bootstrap.len(), 1);
        assert_eq!(parsed.bootstrap[0].1.to_string(), flag);

        let parsed = DiscoverConfig::from_args(&args(&[]), Some(env.as_str())).unwrap();
        assert_eq!(parsed.bootstrap.len(), 2);
        assert_eq!(parsed.bootstrap[0].0.to_string(), b);
        assert_eq!(parsed.bootstrap[1].0.to_string(), a);

        let parsed = DiscoverConfig::from_args(&args(&[]), None).unwrap();
        assert!(parsed.bootstrap.is_empty());
        assert_eq!(parsed.policy, UrlPolicy::Internet);

        let parsed = DiscoverConfig::from_args(
            &args(&[
                "--bootstrap",
                &flag,
                "--bootstrap",
                &flag,
                "--local-provider",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(parsed.bootstrap.len(), 2);
        assert_eq!(parsed.policy, UrlPolicy::Local);
    }

    #[test]
    fn rejects_undialable_bootstrap_addresses() {
        let p = peer();
        for bad in [
            "garbage".to_string(),
            "/ip4/127.0.0.1/tcp/4001".to_string(),
            format!("/dns4/boot.example.org/tcp/4001/p2p/{p}"),
            format!("/ip4/127.0.0.1/udp/4001/quic-v1/p2p/{p}"),
            format!("/ip4/127.0.0.1/tcp/4001/p2p/{p}/p2p-circuit"),
        ] {
            assert!(parse_bootstrap(&bad, UrlPolicy::Internet).is_err(), "{bad}");
            assert!(
                DiscoverConfig::from_args(&args(&["--bootstrap", &bad]), None).is_err(),
                "{bad}"
            );
            assert!(
                DiscoverConfig::from_args(&args(&[]), Some(bad.as_str())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn arch_is_canonical_and_labels_are_checked() {
        let parsed = DiscoverConfig::from_args(&args(&["--arch", "aarch64"]), None).unwrap();
        assert_eq!(parsed.arch, "arm64");
        assert_eq!(
            manifest_key_string("stable", &parsed.arch),
            "/phase/stable/arm64/manifest"
        );
        assert!(DiscoverConfig::from_args(&args(&["--channel", "../x"]), None).is_err());
        assert!(Args::try_parse_from(["phase-discover", "--timeout", "0"]).is_err());
        assert!(Args::try_parse_from(["phase-discover", "--format", "yaml"]).is_err());
    }

    /// The deadline fires although the swarm goes silent: the only bootstrap
    /// peer accepts TCP but never completes a handshake, so after the initial
    /// dial no swarm event arrives. The old loop checked elapsed time only
    /// when an event arrived, so it overran the deadline here.
    #[tokio::test]
    async fn timeout_fires_without_any_swarm_event() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let mut config = config(UrlPolicy::Local);
        config.bootstrap = vec![parse_bootstrap(
            &format!("/ip4/127.0.0.1/tcp/{port}/p2p/{}", peer()),
            UrlPolicy::Local,
        )
        .unwrap()];
        config.timeout = Duration::from_millis(400);

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(10), discover(&config))
            .await
            .expect("discover must return on its own deadline");
        let elapsed = started.elapsed();
        hold.abort();

        assert!(
            matches!(result, Err(DiscoverError::Timeout { .. })),
            "{result:?}"
        );
        assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    /// A peer that refuses connections makes every lookup fail fast; the
    /// client keeps retrying and still stops at the deadline.
    #[tokio::test]
    async fn retries_until_the_deadline_when_peers_are_unreachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut config = config(UrlPolicy::Local);
        config.bootstrap = vec![parse_bootstrap(
            &format!("/ip4/127.0.0.1/tcp/{port}/p2p/{}", peer()),
            UrlPolicy::Local,
        )
        .unwrap()];
        config.timeout = Duration::from_millis(1500);

        let started = std::time::Instant::now();
        let result = discover(&config).await;
        let elapsed = started.elapsed();
        assert!(
            matches!(result, Err(DiscoverError::Timeout { .. })),
            "{result:?}"
        );
        assert!(elapsed >= Duration::from_millis(1500), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    #[test]
    fn timeout_message_lists_rejections() {
        assert_eq!(
            timeout_message(5, &[]),
            "no manifest record found within 5s"
        );
        let message = timeout_message(5, &["record expired 3s ago".to_string()]);
        assert!(
            message.contains("rejected: record expired 3s ago"),
            "{message}"
        );
    }

    #[test]
    fn local_provider_rejects_public_bootstrap_peer() {
        let public = format!("/ip4/203.0.113.7/tcp/4001/p2p/{}", peer());
        assert!(parse_bootstrap(&public, UrlPolicy::Internet).is_ok());
        assert!(parse_bootstrap(&public, UrlPolicy::Local).is_err());

        let local = format!("/ip4/10.0.2.2/tcp/4001/p2p/{}", peer());
        assert!(parse_bootstrap(&local, UrlPolicy::Local).is_ok());

        let ula = format!("/ip6/fd00::1/tcp/4001/p2p/{}", peer());
        assert!(parse_bootstrap(&ula, UrlPolicy::Local).is_ok());

        let v4_mapped = format!("/ip6/::ffff:203.0.113.7/tcp/4001/p2p/{}", peer());
        assert!(parse_bootstrap(&v4_mapped, UrlPolicy::Local).is_err());
    }

    #[test]
    fn local_only_transport_refuses_public_dial_address() {
        let key = libp2p::identity::Keypair::generate_ed25519();
        let inner = tcp::tokio::Transport::new(tcp::Config::default())
            .upgrade(Version::V1)
            .authenticate(noise::Config::new(&key).unwrap())
            .multiplex(yamux::Config::default())
            .boxed();
        let mut transport = LocalOnlyTransport {
            inner,
            local_only: true,
        };
        let public: Multiaddr = "/ip4/203.0.113.7/tcp/4001".parse().unwrap();
        let err = transport
            .dial(
                public.clone(),
                DialOpts {
                    role: libp2p::core::Endpoint::Dialer,
                    port_use: libp2p::core::transport::PortUse::New,
                },
            )
            .err()
            .expect("public address must be refused before socket dial");
        assert!(matches!(err, TransportError::MultiaddrNotSupported(a) if a == public));
    }
}
