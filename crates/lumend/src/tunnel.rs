//! Explicit, short-lived Phase RPC bridge for a trusted lab peer.
use anyhow::{bail, ensure, Context, Result};
use phase_identity::NodeIdentity;
use phase_net::{
    libp2p_identity, Discovery, DiscoveryConfig, PeerCapabilities, PeerId, ReachabilityConfig,
    ShardRpcAdmission, ShardRpcHandler, ShardRpcLocalEndpoint, ShardRpcOpen,
};
use std::{future, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::JoinSet,
};

const IDLE_MS: u64 = 120_000;
const SESSION_MS: u64 = 600_000;
const SLOTS: usize = 4;

pub fn peer_id(identity: &NodeIdentity) -> Result<PeerId> {
    let key =
        libp2p_identity::ed25519::PublicKey::try_from_bytes(&identity.verifying_key().to_bytes())
            .context("derive Phase peer identity")?;
    Ok(libp2p_identity::PublicKey::from(key).to_peer_id())
}

fn discovery(identity: NodeIdentity, outbound: bool) -> Result<Discovery> {
    Discovery::new_with_reachability(
        DiscoveryConfig {
            listen_addr: "/ip4/127.0.0.1/tcp/0".to_string(),
            capabilities: PeerCapabilities {
                supported_kinds: Vec::new(),
                ..Default::default()
            },
            identity: Some(identity),
            ..Default::default()
        },
        ReachabilityConfig {
            outbound_only: outbound,
            relay_client: false,
            dcutr: false,
            autonat_client: false,
            rendezvous_client: false,
            ..Default::default()
        },
    )
}

pub async fn serve(
    identity: NodeIdentity,
    listen: &str,
    allowed: PeerId,
    target: SocketAddr,
) -> Result<()> {
    ensure!(
        target.ip().is_loopback() && target.port() != 0,
        "RPC target must be a nonzero loopback socket"
    );
    let net = discovery(identity, false)?;
    let slots = Arc::new(Semaphore::new(SLOTS));
    let handler = ShardRpcHandler::new(move |peer, open| {
        let slots = slots.clone();
        async move {
            if peer != allowed || open.idle_timeout_ms > IDLE_MS || open.max_session_ms > SESSION_MS
            {
                return ShardRpcAdmission::reject("RPC peer or session bounds refused");
            }
            let Ok(permit) = slots.try_acquire_owned() else {
                return ShardRpcAdmission::reject("RPC helper at capacity");
            };
            match tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(target)).await {
                Ok(Ok(stream)) => ShardRpcAdmission::Accept(
                    ShardRpcLocalEndpoint::new(stream).with_revocation(async move {
                        let _permit = permit;
                        future::pending::<()>().await;
                    }),
                ),
                _ => ShardRpcAdmission::reject("loopback RPC helper unavailable"),
            }
        }
    })
    .with_peer_filter(move |peer| *peer == allowed);
    net.set_shard_rpc_handler(Some(handler))?;
    net.listen(listen).await?;
    let addresses = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let addresses = net.listen_addrs().await?;
            if !addresses.is_empty() {
                return Ok::<_, anyhow::Error>(addresses);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    println!(
        "{}",
        serde_json::json!({
            "peer_id": net.local_peer_id().to_string(),
            "addresses": addresses.iter().map(|a| format!("{a}/p2p/{}", net.local_peer_id())).collect::<Vec<_>>()
        })
    );
    tokio::signal::ctrl_c().await?;
    net.set_shard_rpc_handler(None)?;
    Ok(())
}

pub async fn forward(identity: NodeIdentity, remote: &str, port: u16) -> Result<()> {
    let (_, peer) = remote
        .rsplit_once("/p2p/")
        .context("provide a multiaddr ending in /p2p/<PeerId>")?;
    let peer: PeerId = peer.parse().context("invalid remote PeerId")?;
    let _: phase_net::Multiaddr = remote.parse().context("invalid remote multiaddr")?;
    let net = Arc::new(discovery(identity, true)?);
    net.dial_peer(remote).await?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "{}",
        serde_json::json!({"rpc": listener.local_addr()?.to_string()})
    );
    let mut tasks = JoinSet::new();
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    loop {
        tokio::select! {
            _ = &mut signal => break,
            _ = tasks.join_next(), if !tasks.is_empty() => {},
            incoming = listener.accept() => {
                let (stream, _) = incoming?;
                if tasks.len() >= SLOTS {
                    drop(stream);
                    continue;
                }
                let net = net.clone();
                tasks.spawn(async move {
                    let mut open = ShardRpcOpen::new(NodeIdentity::generate().peer_id_bytes());
                    open.idle_timeout_ms = IDLE_MS;
                    open.max_session_ms = SESSION_MS;
                    match net.open_shard_rpc_tunnel(peer, open).await {
                        Ok(tunnel) => {
                            let report = tunnel.splice(stream, None).await;
                            eprintln!("Phase RPC session ended: {:?}, sent {} bytes, received {} bytes",
                                report.end, report.bytes_to_remote, report.bytes_from_remote);
                        }
                        Err(error) => eprintln!("Phase RPC attach refused: {error}"),
                    }
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

pub fn load_identity(state_dir: &Path) -> Result<NodeIdentity> {
    let dir = super::prepare_state(state_dir)?;
    NodeIdentity::load_or_create(&dir.join("identity.key")).map_err(Into::into)
}

pub fn validate_rpc_target(target: SocketAddr) -> Result<()> {
    if !target.ip().is_loopback() || target.port() == 0 {
        bail!("RPC target must be a nonzero loopback socket");
    }
    Ok(())
}
