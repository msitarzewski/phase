// SPDX-License-Identifier: Apache-2.0

//! Fail-closed SOCKS5 / Tor transport for `phase-net`.
//!
//! Security & privacy invariants:
//! - **Zero clearnet fallback:** When [`TorSocks5Config`] is active on a
//!   `phase-net` swarm, neither direct TCP nor QUIC/UDP transports are
//!   registered at all. Every outbound connection physically traverses the
//!   configured local SOCKS5 proxy (`127.0.0.1:9050` by default) or fails.
//! - **Zero local DNS leaks:** `/dns`, `/dns4`, `/dns6`, and `/onion3` targets
//!   are forwarded verbatim via SOCKS5 `ATYP = 0x03` (domain name) so Tor
//!   resolves them remotely.
//! - **Zero LAN / RFC 1918 bypass:** Private, loopback, link-local, CGNAT,
//!   multicast, unspecified, and `.local`/`.localhost` targets are rejected
//!   before opening a proxy connection (defeating TailsOS's LAN firewall
//!   exemption).
//! - **Circuit isolation (`IsolateSOCKSAuth`):** When enabled (default), sends
//!   distinct RFC 1929 username/password credentials per `(identity, target)`
//!   so Tor isolates circuits instead of multiplexing unrelated destinations.
//! - **No inbound listeners or hole punching:** `listen_on` and
//!   `dial_as_listener` unconditionally fail closed.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::future;
use libp2p::core::transport::{DialOpts, ListenerId, TransportError, TransportEvent};
use libp2p::core::Transport;
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};
use tokio::io::{
    AsyncRead as TokioAsyncRead, AsyncReadExt, AsyncWrite as TokioAsyncWrite, AsyncWriteExt,
    ReadBuf,
};
use tokio::net::TcpStream;

/// Maximum wall-clock duration allowed for TCP connect + SOCKS5 handshake to
/// the local Tor proxy.
const SOCKS5_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Explicit configuration for fail-closed SOCKS5 / Tor transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorSocks5Config {
    /// Local Tor SOCKS5 proxy address (typically `127.0.0.1:9050`).
    pub proxy_addr: SocketAddr,
    /// Require the proxy address itself to be loopback (`127.0.0.1` / `::1`)
    /// unless explicitly overridden.
    pub allow_non_loopback_proxy: bool,
    /// Send RFC 1929 username/password credentials per `(local_peer, target)`
    /// so Tor's `IsolateSOCKSAuth` assigns distinct circuits.
    pub isolate_socks_auth: bool,
    /// Strictly `false` in production. Allows unit/integration tests to dial
    /// loopback mock peers through an in-process mock SOCKS5 server.
    #[doc(hidden)]
    pub allow_private_targets_for_tests: bool,
}

impl TorSocks5Config {
    /// Create a fail-closed production Tor SOCKS5 config targeting `proxy_addr`.
    pub fn new(proxy_addr: SocketAddr) -> Self {
        Self {
            proxy_addr,
            allow_non_loopback_proxy: false,
            isolate_socks_auth: true,
            allow_private_targets_for_tests: false,
        }
    }

    /// Validate proxy address safety bounds.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.proxy_addr.port() == 0 {
            anyhow::bail!("tor_socks5 proxy port must be non-zero");
        }
        if !self.allow_non_loopback_proxy && !self.proxy_addr.ip().is_loopback() {
            anyhow::bail!(
                "tor_socks5 proxy must be a loopback address (127.0.0.1 or ::1), got {}",
                self.proxy_addr
            );
        }
        Ok(())
    }
}

/// Parsed, validated SOCKS5 `CONNECT` target extracted from a `Multiaddr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Socks5Target {
    Ipv4(Ipv4Addr, u16),
    Ipv6(Ipv6Addr, u16),
    Domain(String, u16),
}

impl Socks5Target {
    pub fn port(&self) -> u16 {
        match self {
            Self::Ipv4(_, p) | Self::Ipv6(_, p) | Self::Domain(_, p) => *p,
        }
    }

    pub fn host_label(&self) -> String {
        match self {
            Self::Ipv4(ip, _) => ip.to_string(),
            Self::Ipv6(ip, _) => ip.to_string(),
            Self::Domain(host, _) => host.clone(),
        }
    }
}

/// Reason a `Multiaddr` was rejected by the fail-closed Tor target filter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TorAddressError {
    #[error("empty multiaddr")]
    Empty,
    #[error("unsupported or non-TCP/onion protocol in Tor mode")]
    UnsupportedProtocol,
    #[error("non-global or private network target is blocked in Tor mode")]
    PrivateTargetBlocked,
    #[error("invalid port 0")]
    ZeroPort,
    #[error("invalid or unsafe hostname for Tor SOCKS5")]
    InvalidHost,
}

/// RFC 4648 lowercase Base32 encoder (no padding) for v3 `.onion` 35-byte
/// binary addresses -> 56-character `.onion` labels.
fn encode_base32_lower(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u16 = 0;
    let mut bits: u8 = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u16::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buffer >> bits) & 0x1f) as usize;
            out.push(ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1f) as usize;
        out.push(ALPHABET[idx] as char);
    }
    out
}

fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_ietf_proto = octets[0] == 192 && octets[1] == 0 && octets[2] == 0;
    let is_reserved = octets[0] >= 240;
    let is_this_net = octets[0] == 0;
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_cgnat
        || is_benchmark
        || is_ietf_proto
        || is_reserved
        || is_this_net)
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let is_doc = ip.segments()[0] == 0x2001 && ip.segments()[1] == 0x0db8;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ula
        || is_link_local
        || is_doc)
}

fn validate_tor_hostname(
    raw: &str,
    allow_private_for_tests: bool,
) -> Result<String, TorAddressError> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || host
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Err(TorAddressError::InvalidHost);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        let allowed = match ip {
            IpAddr::V4(v4) => allow_private_for_tests || is_global_ipv4(v4),
            IpAddr::V6(v6) => allow_private_for_tests || is_global_ipv6(v6),
        };
        return if allowed {
            Ok(host)
        } else {
            Err(TorAddressError::PrivateTargetBlocked)
        };
    }
    if !allow_private_for_tests
        && (host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host.ends_with(".lan")
            || host.ends_with(".internal")
            || host.ends_with(".home.arpa")
            || !host.contains('.'))
    {
        return Err(TorAddressError::PrivateTargetBlocked);
    }
    Ok(host)
}

/// Strictly parse and validate a direct Tor dial `Multiaddr`.
///
/// Accepts ONLY:
/// - `/ip4/<global>/tcp/<port>[/p2p/<peer>]`
/// - `/ip6/<global>/tcp/<port>[/p2p/<peer>]`
/// - `/dns[4|6]/<public-host>/tcp/<port>[/p2p/<peer>]`
/// - `/onion3/<56-char-v3-addr>:<port>[/p2p/<peer>]`
pub fn parse_tor_dial_target(
    addr: &Multiaddr,
    allow_private_for_tests: bool,
) -> Result<Socks5Target, TorAddressError> {
    let mut parts: Vec<Protocol<'_>> = addr.iter().collect();
    if matches!(parts.last(), Some(Protocol::P2p(_))) {
        parts.pop();
    }
    match parts.as_slice() {
        [] => Err(TorAddressError::Empty),
        [Protocol::Onion3(onion)] => {
            let port = onion.port();
            if port == 0 {
                return Err(TorAddressError::ZeroPort);
            }
            let encoded = encode_base32_lower(onion.hash());
            Ok(Socks5Target::Domain(format!("{encoded}.onion"), port))
        }
        [Protocol::Ip4(ip), Protocol::Tcp(port)] => {
            if *port == 0 {
                return Err(TorAddressError::ZeroPort);
            }
            if !allow_private_for_tests && !is_global_ipv4(*ip) {
                return Err(TorAddressError::PrivateTargetBlocked);
            }
            Ok(Socks5Target::Ipv4(*ip, *port))
        }
        [Protocol::Ip6(ip), Protocol::Tcp(port)] => {
            if *port == 0 {
                return Err(TorAddressError::ZeroPort);
            }
            if !allow_private_for_tests && !is_global_ipv6(*ip) {
                return Err(TorAddressError::PrivateTargetBlocked);
            }
            Ok(Socks5Target::Ipv6(*ip, *port))
        }
        [Protocol::Dns(host) | Protocol::Dns4(host) | Protocol::Dns6(host), Protocol::Tcp(port)] => {
            if *port == 0 {
                return Err(TorAddressError::ZeroPort);
            }
            let clean = validate_tor_hostname(host.as_ref(), allow_private_for_tests)?;
            Ok(Socks5Target::Domain(clean, *port))
        }
        _ => Err(TorAddressError::UnsupportedProtocol),
    }
}

/// Returns `true` if `addr` is safe to record or dial when Tor SOCKS5 mode is
/// enabled. Permits both direct Tor-routable addresses and `/p2p-circuit`
/// addresses whose outer relay hop is Tor-routable.
pub fn is_allowed_tor_multiaddr(addr: &Multiaddr, allow_private_for_tests: bool) -> bool {
    let mut outer = Multiaddr::empty();
    for proto in addr.iter() {
        if matches!(proto, Protocol::P2pCircuit) {
            break;
        }
        outer.push(proto);
    }
    parse_tor_dial_target(&outer, allow_private_for_tests).is_ok()
}

/// Safe `futures::io::{AsyncRead, AsyncWrite}` wrapper around `tokio::net::TcpStream`
/// (zero `unsafe` code, zero extra compat crates).
#[derive(Debug)]
pub struct Socks5Stream {
    inner: TcpStream,
}

impl Socks5Stream {
    fn new(inner: TcpStream) -> Self {
        let _ = inner.set_nodelay(true);
        Self { inner }
    }
}

impl futures::io::AsyncRead for Socks5Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut read_buf = ReadBuf::new(buf);
        match Pin::new(&mut self.inner).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok(read_buf.filled().len())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }
}

impl futures::io::AsyncWrite for Socks5Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Fail-closed libp2p `Transport` that dials exclusively through a local
/// SOCKS5 / Tor proxy and refuses all direct listeners and hole punching.
#[derive(Debug, Clone)]
pub struct Socks5TorTransport {
    config: TorSocks5Config,
    isolation_salt: String,
}

impl Socks5TorTransport {
    pub fn new(config: TorSocks5Config, local_peer_id: PeerId) -> Self {
        let peer_str = local_peer_id.to_string();
        let suffix: String = peer_str
            .chars()
            .rev()
            .take(16)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        Self {
            config,
            isolation_salt: format!("phase-{suffix}"),
        }
    }
}

fn socks5_isolation_creds(salt: &str, target: &Socks5Target) -> (Vec<u8>, Vec<u8>) {
    let mut user = format!("{salt}:{}", target.host_label());
    user.truncate(128);
    let mut pass = format!("p:{}", target.port());
    pass.truncate(64);
    (user.into_bytes(), pass.into_bytes())
}

async fn socks5_connect(
    proxy_addr: SocketAddr,
    target: Socks5Target,
    isolate_auth: bool,
    isolation_salt: String,
) -> io::Result<Socks5Stream> {
    let mut stream = TcpStream::connect(proxy_addr).await?;
    let _ = stream.set_nodelay(true);

    // 1. RFC 1928 method selection: prefer RFC 1929 username/password (0x02)
    // for Tor `IsolateSOCKSAuth`, allowing no-auth (0x00) if proxy only
    // supports unauthenticated SOCKS5.
    if isolate_auth {
        stream.write_all(&[0x05, 0x02, 0x02, 0x00]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    let mut method_reply = [0u8; 2];
    stream.read_exact(&mut method_reply).await?;
    if method_reply[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected SOCKS version {}", method_reply[0]),
        ));
    }
    match method_reply[1] {
        0x00 => {}
        0x02 if isolate_auth => {
            let (user, pass) = socks5_isolation_creds(&isolation_salt, &target);
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01); // RFC 1929 subnegotiation version
            auth.push(user.len() as u8);
            auth.extend_from_slice(&user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(&pass);
            stream.write_all(&auth).await?;
            let mut auth_reply = [0u8; 2];
            stream.read_exact(&mut auth_reply).await?;
            if auth_reply[0] != 0x01 || auth_reply[1] != 0x00 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "SOCKS5 IsolateSOCKSAuth rejected (status {})",
                        auth_reply[1]
                    ),
                ));
            }
        }
        0xff => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SOCKS5 proxy rejected all authentication methods",
            ));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 proxy selected unsupported auth method {other:#x}"),
            ));
        }
    }

    // 2. RFC 1928 CONNECT request.
    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER=5, CMD=CONNECT, RSV=0
    match &target {
        Socks5Target::Ipv4(ip, port) => {
            req.push(0x01);
            req.extend_from_slice(&ip.octets());
            req.extend_from_slice(&port.to_be_bytes());
        }
        Socks5Target::Ipv6(ip, port) => {
            req.push(0x04);
            req.extend_from_slice(&ip.octets());
            req.extend_from_slice(&port.to_be_bytes());
        }
        Socks5Target::Domain(host, port) => {
            let host_bytes = host.as_bytes();
            if host_bytes.is_empty() || host_bytes.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "SOCKS5 domain name exceeds 255 bytes",
                ));
            }
            req.push(0x03);
            req.push(host_bytes.len() as u8);
            req.extend_from_slice(host_bytes);
            req.extend_from_slice(&port.to_be_bytes());
        }
    }
    stream.write_all(&req).await?;

    // 3. Parse RFC 1928 CONNECT reply and consume bound address completely.
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    if header[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid SOCKS5 reply version {}", header[0]),
        ));
    }
    if header[1] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 CONNECT failed with reply code {:#x}", header[1]),
        ));
    }
    match header[3] {
        0x01 => {
            let mut sink = [0u8; 6]; // IPv4 (4) + port (2)
            stream.read_exact(&mut sink).await?;
        }
        0x04 => {
            let mut sink = [0u8; 18]; // IPv6 (16) + port (2)
            stream.read_exact(&mut sink).await?;
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            stream.read_exact(&mut len_buf).await?;
            let mut sink = vec![0u8; usize::from(len_buf[0]) + 2];
            stream.read_exact(&mut sink).await?;
        }
        atyp => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 reply returned unknown ATYP {atyp:#x}"),
            ));
        }
    }

    Ok(Socks5Stream::new(stream))
}

impl Transport for Socks5TorTransport {
    type Output = Socks5Stream;
    type Error = io::Error;
    type ListenerUpgrade = future::Ready<Result<Self::Output, Self::Error>>;
    type Dial = Pin<Box<dyn Future<Output = Result<Self::Output, Self::Error>> + Send>>;

    fn listen_on(
        &mut self,
        _id: ListenerId,
        addr: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        // Fail closed: Tor SOCKS5 clients never open direct inbound listeners.
        Err(TransportError::MultiaddrNotSupported(addr))
    }

    fn remove_listener(&mut self, _id: ListenerId) -> bool {
        false
    }

    fn dial(
        &mut self,
        addr: Multiaddr,
        opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        if opts.role.is_listener() {
            return Err(TransportError::MultiaddrNotSupported(addr));
        }
        let target = parse_tor_dial_target(&addr, self.config.allow_private_targets_for_tests)
            .map_err(|_| TransportError::MultiaddrNotSupported(addr))?;
        let proxy_addr = self.config.proxy_addr;
        let isolate_auth = self.config.isolate_socks_auth;
        let salt = self.isolation_salt.clone();

        Ok(Box::pin(async move {
            tokio::time::timeout(
                SOCKS5_HANDSHAKE_TIMEOUT,
                socks5_connect(proxy_addr, target, isolate_auth, salt),
            )
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "Tor SOCKS5 handshake timed out")
            })?
        }))
    }

    fn poll(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_tor_dial_target_accepts_global_tcp_dns_and_onion3_and_blocks_private_or_udp() {
        // Public IPv4 TCP
        let pub_v4: Multiaddr = "/ip4/203.0.113.10/tcp/443".parse().unwrap();
        assert_eq!(
            parse_tor_dial_target(&pub_v4, false),
            Err(TorAddressError::PrivateTargetBlocked) // RFC 5737 documentation range is non-global
        );
        let real_pub: Multiaddr = "/ip4/1.1.1.1/tcp/443".parse().unwrap();
        assert_eq!(
            parse_tor_dial_target(&real_pub, false).unwrap(),
            Socks5Target::Ipv4(Ipv4Addr::new(1, 1, 1, 1), 443)
        );

        // DNS4 passed verbatim as domain (zero local DNS resolution)
        let dns_addr: Multiaddr = "/dns4/relay.phasebased.net/tcp/443".parse().unwrap();
        assert_eq!(
            parse_tor_dial_target(&dns_addr, false).unwrap(),
            Socks5Target::Domain("relay.phasebased.net".to_string(), 443)
        );

        // v3 Onion service (/onion3/<56-char>:<port>)
        let onion_str = "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:4001";
        let onion_addr: Multiaddr = onion_str.parse().unwrap();
        assert_eq!(
            parse_tor_dial_target(&onion_addr, false).unwrap(),
            Socks5Target::Domain(
                "vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd.onion".to_string(),
                4001
            )
        );

        // Blocked private / LAN / loopback / QUIC / UDP targets
        for blocked in [
            "/ip4/127.0.0.1/tcp/4001",
            "/ip4/10.0.0.5/tcp/4001",
            "/ip4/192.168.1.42/tcp/4001",
            "/ip4/172.16.0.10/tcp/4001",
            "/ip4/169.254.1.1/tcp/4001",
            "/ip4/100.64.0.1/tcp/4001",
            "/ip6/::1/tcp/4001",
            "/ip6/fe80::1/tcp/4001",
            "/ip6/fc00::1/tcp/4001",
            "/dns4/localhost/tcp/4001",
            "/dns4/printer.local/tcp/4001",
            "/ip4/1.1.1.1/udp/4001/quic-v1",
            "/ip4/1.1.1.1/tcp/0",
        ] {
            let ma: Multiaddr = blocked.parse().unwrap();
            assert!(
                parse_tor_dial_target(&ma, false).is_err(),
                "expected {blocked} to be rejected in Tor mode"
            );
        }

        // Circuit relay multiaddr allowed iff outer relay hop is Tor-routable
        let relay_ok: Multiaddr =
            "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:4001/p2p-circuit"
                .parse()
                .unwrap();
        assert!(is_allowed_tor_multiaddr(&relay_ok, false));
        let relay_lan: Multiaddr = "/ip4/192.168.1.10/tcp/4001/p2p-circuit".parse().unwrap();
        assert!(!is_allowed_tor_multiaddr(&relay_lan, false));
    }

    #[test]
    fn tor_socks5_config_rejects_non_loopback_proxy_by_default() {
        let ok = TorSocks5Config::new("127.0.0.1:9050".parse().unwrap());
        assert!(ok.validate().is_ok());

        let remote = TorSocks5Config::new("192.168.1.2:9050".parse().unwrap());
        assert!(remote.validate().is_err());

        let zero_port = TorSocks5Config::new("127.0.0.1:0".parse().unwrap());
        assert!(zero_port.validate().is_err());
    }

    #[tokio::test]
    async fn socks5_connect_performs_isolate_auth_and_domain_connect_and_fails_closed_when_down() {
        // Spin up a tiny mock SOCKS5 server that requires RFC 1929 auth (0x02)
        // and verifies the exact ATYP=0x03 `.onion` CONNECT request.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x02, 0x00]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            // RFC 1929 username/password auth
            let mut ver_ulen = [0u8; 2];
            sock.read_exact(&mut ver_ulen).await.unwrap();
            assert_eq!(ver_ulen[0], 0x01);
            let mut user = vec![0u8; usize::from(ver_ulen[1])];
            sock.read_exact(&mut user).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; usize::from(plen[0])];
            sock.read_exact(&mut pass).await.unwrap();
            assert!(String::from_utf8_lossy(&user).contains(".onion"));
            assert_eq!(String::from_utf8_lossy(&pass), "p:4001");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            // CONNECT request
            let mut hdr = [0u8; 4];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr, [0x05, 0x01, 0x00, 0x03]);
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.unwrap();
            let mut domain = vec![0u8; usize::from(dlen[0])];
            sock.read_exact(&mut domain).await.unwrap();
            let mut port_bytes = [0u8; 2];
            sock.read_exact(&mut port_bytes).await.unwrap();
            assert_eq!(
                String::from_utf8(domain).unwrap(),
                "vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd.onion"
            );
            assert_eq!(u16::from_be_bytes(port_bytes), 4001);

            // Reply success + echo payload
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut ping = [0u8; 4];
            sock.read_exact(&mut ping).await.unwrap();
            sock.write_all(&ping).await.unwrap();
        });

        let onion_addr: Multiaddr =
            "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:4001"
                .parse()
                .unwrap();
        let target = parse_tor_dial_target(&onion_addr, false).unwrap();
        let mut stream = socks5_connect(proxy_addr, target, true, "phase-test".to_string())
            .await
            .unwrap();
        use futures::{AsyncReadExt as _, AsyncWriteExt as _};
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"ping");
        server.await.unwrap();

        // Proxy-down fail-closed: closed port returns error, zero direct fallback.
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let err = socks5_connect(
            dead_addr,
            Socks5Target::Ipv4(Ipv4Addr::new(1, 1, 1, 1), 443),
            true,
            "phase-test".to_string(),
        )
        .await;
        assert!(err.is_err());
    }
}
