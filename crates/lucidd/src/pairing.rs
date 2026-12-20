// SPDX-License-Identifier: AGPL-3.0-or-later

//! Operator-authorized pairing over Phase's authenticated Noise streams.
//! Only signed, expiring routing pointers are published to Kademlia.

use std::collections::HashMap;
use std::future::Future;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use curve25519_dalek::{
    ristretto::{CompressedRistretto, RistrettoPoint},
    scalar::Scalar,
    traits::IsIdentity,
};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use phase_net::{
    read_pair_frame, write_pair_frame, Discovery, Multiaddr, PeerId, PAIR_STREAM_TIMEOUT_SECS,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2_11::{Digest, Sha256, Sha512};
use tokio::{sync::watch, time::Instant};

use crate::consumer::{issuer_fingerprint, unix_seconds, verify, Approval, ConsumerControl};
use crate::policy::PolicyEngine;
use crate::shard_worker::ed25519_pubkey_hex_for_peer;

pub const PAIR_SLOT_DOMAIN: &str = "phase/lucid-pair-slot/v1";
const DISCOVERABLE_TTL: u64 = 120;
const SAS_TTL: u64 = 60;
const SLOT_TTL: u64 = 300;
const CLOCK_SKEW_SECS: u64 = 60;
const TERMINAL_RETENTION_SECS: u64 = 30;
const MAX_ATTEMPTS: u8 = 3;
const MAX_SESSIONS: usize = 32;
const MAX_SLOT_ADDRESSES: usize = 8;
const SLOT_LOOKUPS: usize = 4;
const HANDSHAKE_TTL: Duration = Duration::from_secs(4);
const STREAM_TTL: Duration = Duration::from_secs(PAIR_STREAM_TIMEOUT_SECS - 1);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PairMode {
    Sas,
    Pake,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PairRole {
    Initiator,
    Responder,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PairState {
    WaitingPeer,
    AwaitingConfirm,
    WaitingRemoteConfirm,
    Completed,
    Failed,
    Cancelled,
    Burned,
    Expired,
}

impl PairState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Burned | Self::Expired
        )
    }

    fn message(self) -> &'static str {
        match self {
            Self::WaitingPeer => "Waiting for the other device.",
            Self::AwaitingConfirm => "Compare the six digits on both devices.",
            Self::WaitingRemoteConfirm => "Waiting for the other device to finish pairing.",
            Self::Completed => "Pairing complete.",
            Self::Failed => "Pairing failed. Check the code or try again.",
            Self::Cancelled => "Pairing was cancelled.",
            Self::Burned => "This code was locked after too many wrong tries.",
            Self::Expired => "Pairing expired.",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct PairSessionInfo {
    pub session_id: String,
    pub mode: PairMode,
    pub role: PairRole,
    pub state: PairState,
    pub peer_id: Option<String>,
    pub peer_fingerprint: Option<String>,
    pub peer_label: Option<String>,
    pub sas_code: Option<String>,
    pub code: Option<String>,
    pub mutual_requested: bool,
    pub mutual_granted: Option<bool>,
    pub attempts_remaining: Option<u8>,
    pub expires_at: u64,
    pub message: String,
}

#[derive(Serialize)]
pub struct NearbyPeer {
    peer_id: String,
    fingerprint: String,
    label: String,
    addresses: Vec<String>,
    already_enrolled: bool,
    enrollment_direction: &'static str,
}

#[derive(Serialize)]
pub struct NearbyPeers {
    pub available: bool,
    pub reason: Option<&'static str>,
    pub discoverable_until: Option<u64>,
    pub local_label: String,
    pub peers: Vec<NearbyPeer>,
}

#[derive(Clone, Copy)]
struct Lifetime {
    deadline: Instant,
    expires_at: u64,
}

impl Lifetime {
    fn new(seconds: u64) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(seconds),
            expires_at: unix_seconds() + seconds,
        }
    }

    fn expired(self) -> bool {
        Instant::now() >= self.deadline || unix_seconds() >= self.expires_at
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Directive {
    Pending,
    Approve { accept_mutual: bool },
    Committing,
    Stop,
}

#[derive(Clone)]
struct CodeSecret {
    slot: u16,
    generator: RistrettoPoint,
    mutual: bool,
}

struct Session {
    info: PairSessionInfo,
    life: Lifetime,
    ended_at: Option<Instant>,
    directive: watch::Sender<Directive>,
    secret: Option<CodeSecret>,
    attempt_gen: u64,
}

impl Session {
    fn new(id: String, mode: PairMode, role: PairRole, life: Lifetime, mutual: bool) -> Self {
        Self {
            info: PairSessionInfo {
                session_id: id,
                mode,
                role,
                state: PairState::WaitingPeer,
                peer_id: None,
                peer_fingerprint: None,
                peer_label: None,
                sas_code: None,
                code: None,
                mutual_requested: mutual,
                mutual_granted: None,
                attempts_remaining: None,
                expires_at: life.expires_at,
                message: PairState::WaitingPeer.message().into(),
            },
            life,
            ended_at: None,
            directive: watch::Sender::new(Directive::Pending),
            secret: None,
            attempt_gen: 0,
        }
    }

    fn identify_peer(&mut self, peer: PeerId) {
        self.info.peer_id = Some(peer.to_string());
        self.info.peer_fingerprint = fingerprint(&peer);
        self.info.peer_label = Some(device_label(&peer));
    }

    fn set_state(&mut self, state: PairState) {
        self.info.state = state;
        self.info.message = state.message().into();
        if state.is_terminal() {
            self.ended_at.get_or_insert_with(Instant::now);
            self.secret = None;
            self.info.code = None;
            if state != PairState::Completed {
                self.directive.send_replace(Directive::Stop);
            }
        }
    }

    fn committing(&self) -> bool {
        *self.directive.borrow() == Directive::Committing
    }

    fn require_active(&self) -> Result<()> {
        ensure!(
            !self.info.state.is_terminal() && !self.life.expired(),
            "pairing session is no longer active"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Sessions {
    discoverable: Option<Lifetime>,
    entries: HashMap<String, Session>,
    handler_installed: bool,
    last_attempt_gen: u64,
}

impl Sessions {
    fn expire(&mut self) {
        if self.discoverable.is_some_and(Lifetime::expired) {
            self.discoverable = None;
        }
        let retention = Duration::from_secs(TERMINAL_RETENTION_SECS);
        for session in self.entries.values_mut() {
            if !session.info.state.is_terminal() && !session.committing() && session.life.expired()
            {
                session.set_state(PairState::Expired);
            }
        }
        self.entries.retain(|_, session| {
            !session.info.state.is_terminal()
                || session
                    .ended_at
                    .is_none_or(|ended| ended.elapsed() < retention)
        });
    }

    fn insert(&mut self, mut session: Session) -> Result<(PairSessionInfo, u64)> {
        let id = session.info.session_id.clone();
        ensure!(
            !self.entries.contains_key(&id),
            "pairing session already exists"
        );
        if self.entries.len() >= MAX_SESSIONS {
            let oldest = self
                .entries
                .values()
                .filter(|entry| entry.info.state.is_terminal())
                .min_by_key(|entry| entry.life.deadline)
                .map(|entry| entry.info.session_id.clone())
                .context("too many active pairing sessions")?;
            self.entries.remove(&oldest);
        }
        // A spoken-code retry reuses the wire ID, even after pruning the previous entry.
        self.last_attempt_gen = self
            .last_attempt_gen
            .checked_add(1)
            .context("pairing generation exhausted")?;
        session.attempt_gen = self.last_attempt_gen;
        let info = session.info.clone();
        self.entries.insert(id, session);
        Ok((info, self.last_attempt_gen))
    }

    fn get_mut(&mut self, id: &str) -> Result<&mut Session> {
        self.entries.get_mut(id).context("unknown pairing session")
    }

    /// The test and reservation are under one mutex. Each wrong confirmation
    /// consumes a guess, including when multiple handshakes already sent Yb.
    fn verify_joiner(&mut self, id: &str, keys: &PakeKeys, mac: &[u8; 32], peer: PeerId) -> Guess {
        let Ok(session) = self.get_mut(id) else {
            return Guess::Closed;
        };
        if session.require_active().is_err() || session.secret.is_none() {
            return Guess::Closed;
        }
        let Some(attempts) = session.info.attempts_remaining.as_mut() else {
            return Guess::Closed;
        };
        if *attempts == 0 {
            return Guess::Closed;
        }
        if !keys.verify_joiner(mac) {
            *attempts -= 1;
            if *attempts == 0 {
                session.set_state(PairState::Burned);
                return Guess::Burned;
            }
            return Guess::Wrong;
        }
        session.secret = None;
        session.identify_peer(peer);
        session.set_state(PairState::WaitingRemoteConfirm);
        Guess::Accepted
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guess {
    Accepted,
    Wrong,
    Burned,
    Closed,
}

/// One local pairing coordinator owns admission and session transitions. The
/// stream handler holds a weak reference so it cannot keep the daemon alive.
pub struct PairingControl {
    discovery: Arc<Discovery>,
    consumer: Arc<ConsumerControl>,
    sessions: Mutex<Sessions>,
    publishing: tokio::sync::Mutex<()>,
    weak: Weak<Self>,
    #[cfg(test)]
    allow_non_mdns_sas_for_tests: AtomicBool,
}

impl PairingControl {
    pub fn new(discovery: Arc<Discovery>, consumer: Arc<ConsumerControl>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            discovery,
            consumer,
            sessions: Mutex::default(),
            publishing: tokio::sync::Mutex::default(),
            weak: weak.clone(),
            #[cfg(test)]
            allow_non_mdns_sas_for_tests: AtomicBool::new(false),
        })
    }

    fn sessions(&self) -> Result<MutexGuard<'_, Sessions>> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow!("pairing unavailable"))?;
        sessions.expire();
        self.sync_handler(&mut sessions)?;
        Ok(sessions)
    }

    fn sync_handler(&self, sessions: &mut Sessions) -> Result<()> {
        let needs_handler = sessions.discoverable.is_some()
            || sessions
                .entries
                .values()
                .any(|entry| entry.secret.is_some());
        if needs_handler == sessions.handler_installed {
            return Ok(());
        }
        let weak = self.weak.clone();
        self.discovery.set_pair_handler(if needs_handler {
            Some(Arc::new(move |peer, stream| {
                let control = weak.upgrade();
                Box::pin(async move {
                    if let Some(control) = control {
                        control.receive_inbound(peer, stream).await;
                    }
                })
            }))
        } else {
            None
        })?;
        sessions.handler_installed = needs_handler;
        Ok(())
    }

    pub async fn list_nearby(
        &self,
        discoverable: Option<bool>,
        policy: &PolicyEngine,
        tor: bool,
    ) -> Result<NearbyPeers> {
        let local_label = device_label(self.discovery.local_peer_id());
        if !self.discovery.mdns_enabled() {
            return Ok(NearbyPeers {
                available: false,
                reason: Some(if tor { "tor_mode" } else { "outbound_only" }),
                discoverable_until: None,
                local_label,
                peers: Vec::new(),
            });
        }

        let discoverable_until = {
            let mut sessions = self.sessions()?;
            if let Some(armed) = discoverable {
                sessions.discoverable = armed.then(|| Lifetime::new(DISCOVERABLE_TTL));
                if let Err(error) = self.sync_handler(&mut sessions) {
                    sessions.discoverable = None;
                    return Err(error);
                }
            }
            sessions.discoverable.map(|window| window.expires_at)
        };
        let peers = self
            .discovery
            .nearby_mdns_peers()
            .await?
            .into_iter()
            .filter_map(|peer| {
                let dir = self
                    .consumer
                    .peer_enrollment_direction(&peer.peer_id, policy);
                Some(NearbyPeer {
                    peer_id: peer.peer_id.to_string(),
                    fingerprint: fingerprint(&peer.peer_id)?,
                    label: device_label(&peer.peer_id),
                    addresses: peer.addresses.iter().map(ToString::to_string).collect(),
                    already_enrolled: dir != "none",
                    enrollment_direction: match dir {
                        "outbound_only" => "outbound",
                        "inbound_only" => "inbound",
                        direction => direction,
                    },
                })
            })
            .collect();
        Ok(NearbyPeers {
            available: true,
            reason: None,
            discoverable_until,
            local_label,
            peers,
        })
    }

    pub fn pending(&self) -> Result<Vec<PairSessionInfo>> {
        let mut sessions: Vec<_> = self
            .sessions()?
            .entries
            .values()
            .map(|entry| entry.info.clone())
            .collect();
        sessions.sort_by(|a, b| (b.expires_at, &b.session_id).cmp(&(a.expires_at, &a.session_id)));
        Ok(sessions)
    }

    pub fn confirm(&self, id: &str, approve: bool, accept_mutual: bool) -> Result<PairSessionInfo> {
        let mut sessions = self.sessions()?;
        let session = sessions.get_mut(id)?;
        session.require_active()?;
        ensure!(
            session.info.mode == PairMode::Sas && session.info.state == PairState::AwaitingConfirm,
            "pairing is not awaiting local confirmation"
        );
        if approve {
            session.set_state(PairState::WaitingRemoteConfirm);
            session
                .directive
                .send_replace(Directive::Approve { accept_mutual });
        } else {
            session.set_state(PairState::Cancelled);
        }
        Ok(session.info.clone())
    }

    pub fn cancel(&self, id: &str) -> Result<()> {
        let mut sessions = self.sessions()?;
        let session = sessions.get_mut(id)?;
        if !session.info.state.is_terminal() {
            ensure!(!session.committing(), "pairing is already committing");
            session.set_state(PairState::Cancelled);
        }
        self.sync_handler(&mut sessions)
    }

    pub async fn start_nearby(
        self: &Arc<Self>,
        peer: PeerId,
        mutual: bool,
    ) -> Result<PairSessionInfo> {
        ensure!(
            self.discovery.mdns_enabled(),
            "nearby pairing is unavailable"
        );
        let peer = self
            .discovery
            .nearby_mdns_peers()
            .await?
            .into_iter()
            .find(|entry| entry.peer_id == peer)
            .context("device is no longer visible on nearby Wi-Fi")?;
        self.start_sas(peer.peer_id, peer.addresses, mutual)
    }

    fn start_sas(
        self: &Arc<Self>,
        peer: PeerId,
        addresses: Vec<Multiaddr>,
        mutual: bool,
    ) -> Result<PairSessionInfo> {
        ensure!(
            self.discovery.mdns_enabled(),
            "nearby pairing is unavailable"
        );
        ensure!(
            fingerprint(&peer).is_some() && peer != *self.discovery.local_peer_id(),
            "invalid pairing peer"
        );
        let id = session_id();
        let life = Lifetime::new(SAS_TTL);
        let mut entry = Session::new(id.clone(), PairMode::Sas, PairRole::Initiator, life, mutual);
        entry.identify_peer(peer);
        let stop = entry.directive.subscribe();
        let (info, attempt_gen) = self.sessions()?.insert(entry)?;

        let control = self.clone();
        let task = SessionTask::new(control.clone(), id.clone(), attempt_gen);
        tokio::spawn(async move {
            let result = run_session(life.deadline, stop, async {
                let mut stream = control.discovery.open_pair_stream(peer, addresses).await?;
                let nonce = os_random()?;
                let commitment =
                    sas_commitment(&id, control.discovery.local_peer_id(), &nonce, mutual);
                send(
                    &mut stream,
                    &Hello::Sas {
                        session_id: id.clone(),
                        nonce_commitment: commitment,
                        mutual,
                    },
                )
                .await?;
                let remote_nonce = match receive_frame(&mut stream).await? {
                    Frame::SasHello { session_id, nonce } if session_id == id => nonce,
                    _ => bail!("invalid SAS response"),
                };
                send(
                    &mut stream,
                    &Frame::SasReveal {
                        session_id: id.clone(),
                        nonce,
                    },
                )
                .await?;
                let exchange = SasExchange {
                    task: &task,
                    wire_id: &id,
                    peer,
                    local_nonce: nonce,
                    remote_nonce,
                    mutual,
                    role: PairRole::Initiator,
                };
                control.sas_confirm(&mut stream, exchange).await
            })
            .await;
            task.finish(result);
        });
        Ok(info)
    }

    /// Store the short-lived slot pointer. Its signature covers exactly
    /// the public routing fields. The code stays in this coordinator.
    pub async fn create_pair_code(self: &Arc<Self>, mutual: bool) -> Result<PairSessionInfo> {
        let _publisher = self
            .publishing
            .try_lock()
            .map_err(|_| anyhow!("a code is already being created"))?;
        let mut slot = None;
        for _ in 0..SLOT_LOOKUPS {
            let candidate = random_slot()?;
            if self.slot_records(candidate).await?.is_empty() {
                slot = Some(candidate);
                break;
            }
        }
        let slot = slot.context("could not reserve a spoken-code slot")?;
        let id = session_id();
        let words: [u8; 4] = os_random()?;
        let first = usize::from(u16::from_be_bytes([words[0], words[1]]) & 1023);
        let second = usize::from(u16::from_be_bytes([words[2], words[3]]) & 1023);
        let code = SpokenCode {
            slot,
            first,
            second,
        };
        let snapshot = self.discovery.reachability_snapshot().await?;
        let mut addrs = snapshot.external_addresses;
        addrs.extend(snapshot.listen_addresses);
        let mut unique = std::collections::HashSet::new();
        addrs.retain(|addr| {
            let text = addr.to_string();
            !text.starts_with("/ip4/0.0.0.0/")
                && !text.starts_with("/ip6/::/")
                && unique.insert(addr.clone())
        });
        let non_loopback: Vec<_> = addrs
            .iter()
            .filter(|addr| {
                let text = addr.to_string();
                !text.starts_with("/ip4/127.") && !text.starts_with("/ip6/::1/")
            })
            .cloned()
            .collect();
        if !non_loopback.is_empty() {
            addrs = non_loopback;
        }
        let life = Lifetime::new(SLOT_TTL);
        let body = SlotBody {
            slot,
            session_id: id.clone(),
            inviter_peer_id: self.discovery.local_peer_id().to_string(),
            addrs: addrs
                .iter()
                .take(MAX_SLOT_ADDRESSES)
                .map(ToString::to_string)
                .collect(),
            expires_at: life.expires_at,
        };
        let signature = self.consumer.sign_pair_pointer(PAIR_SLOT_DOMAIN, &body)?;
        let record = serde_json::to_vec(&PairingSlotRecord { body, signature })?;
        let mut entry = Session::new(
            id.clone(),
            PairMode::Pake,
            PairRole::Responder,
            life,
            mutual,
        );
        entry.info.code = Some(code.display());
        entry.info.attempts_remaining = Some(MAX_ATTEMPTS);
        entry.secret = Some(CodeSecret {
            slot,
            generator: code.generator(&id),
            mutual,
        });
        let attempt_gen = {
            let mut sessions = self.sessions()?;
            let (_, attempt_gen) = sessions.insert(entry)?;
            if let Err(error) = self.sync_handler(&mut sessions) {
                sessions.entries.remove(&id);
                return Err(error);
            }
            attempt_gen
        };
        // Clean up if publishing fails or the request is dropped in flight.
        let mut publication = SessionTask::new(self.clone(), id.clone(), attempt_gen);
        self.discovery
            .publish_kad_record(slot_dht_key(slot), record)
            .await?;
        let info = publication.session(&mut *self.sessions()?)?.info.clone();
        publication.disarm();
        Ok(info)
    }

    async fn slot_records(&self, slot: u16) -> Result<Vec<VerifiedSlot>> {
        let mut slots = self
            .discovery
            .get_kad_record(slot_dht_key(slot))
            .await?
            .iter()
            .filter_map(|value| verify_slot(value, slot).ok())
            .collect::<Vec<_>>();
        slots.dedup_by(|a, b| a.body == b.body);
        Ok(slots)
    }

    pub async fn join_pair_code(
        self: &Arc<Self>,
        raw: &str,
        accept_mutual: bool,
    ) -> Result<PairSessionInfo> {
        let code = SpokenCode::parse(raw)?;
        let mut records = self.slot_records(code.slot).await?;
        ensure!(
            records.len() <= 1,
            "spoken-code slot has conflicting records; ask for a new code"
        );
        let slot = records
            .pop()
            .context("spoken code was not found or has expired")?;
        ensure!(
            &slot.peer != self.discovery.local_peer_id(),
            "cannot join your own spoken code"
        );
        let id = slot.body.session_id;
        let life = Lifetime::new(
            slot.body
                .expires_at
                .saturating_sub(unix_seconds())
                .min(SAS_TTL),
        );
        let mut entry = Session::new(id.clone(), PairMode::Pake, PairRole::Initiator, life, false);
        entry.identify_peer(slot.peer);
        let stop = entry.directive.subscribe();
        let (info, attempt_gen) = {
            let mut sessions = self.sessions()?;
            // A user may retry after a mistyped, cancelled, or expired attempt on the same slot.
            if let Some(previous) = sessions.entries.get(&id) {
                if previous.info.role == PairRole::Initiator && previous.info.mode == PairMode::Pake
                {
                    match previous.info.state {
                        PairState::Burned => return Ok(previous.info.clone()),
                        PairState::Failed | PairState::Cancelled | PairState::Expired => {
                            sessions.entries.remove(&id);
                        }
                        _ => {}
                    }
                }
            }
            sessions.insert(entry)?
        };
        let control = self.clone();
        let task = SessionTask::new(control.clone(), id.clone(), attempt_gen);
        tokio::spawn(async move {
            let result = run_session(life.deadline, stop, async {
                let mut stream = control
                    .discovery
                    .open_pair_stream(slot.peer, slot.addrs)
                    .await?;
                control
                    .pake_joiner(&mut stream, &task, slot.peer, &code, accept_mutual)
                    .await
            })
            .await;
            task.finish(result);
        });
        Ok(info)
    }

    async fn receive_inbound(self: Arc<Self>, peer: PeerId, mut stream: impl PairStream) {
        // Recheck before reading even if phase-net cloned a now-stale handler.
        let admission = self
            .sessions()
            .is_ok_and(|sessions| sessions.handler_installed);
        if !admission || fingerprint(&peer).is_none() {
            return;
        }
        let Ok(Ok(hello)) =
            tokio::time::timeout(HANDSHAKE_TTL, receive::<Hello>(&mut stream)).await
        else {
            return;
        };
        match hello {
            Hello::Sas {
                session_id: wire_id,
                nonce_commitment,
                mutual,
            } => {
                let Ok((task, deadline, stop)) = self.admit_sas(&wire_id, peer, mutual).await
                else {
                    return;
                };
                let result = run_session(deadline, stop, async {
                    let local_nonce = os_random()?;
                    send(
                        &mut stream,
                        &Frame::SasHello {
                            session_id: wire_id.clone(),
                            nonce: local_nonce,
                        },
                    )
                    .await?;
                    let remote_nonce =
                        match tokio::time::timeout(HANDSHAKE_TTL, receive_frame(&mut stream))
                            .await??
                        {
                            Frame::SasReveal { session_id, nonce } if session_id == wire_id => {
                                nonce
                            }
                            _ => bail!("expected SAS nonce reveal"),
                        };
                    let expected = sas_commitment(&wire_id, &peer, &remote_nonce, mutual);
                    ensure!(
                        ct_eq_32(&expected, &nonce_commitment),
                        "SAS nonce commitment mismatch"
                    );
                    let exchange = SasExchange {
                        task: &task,
                        wire_id: &wire_id,
                        peer,
                        local_nonce,
                        remote_nonce,
                        mutual,
                        role: PairRole::Responder,
                    };
                    self.sas_confirm(&mut stream, exchange).await
                })
                .await;
                task.finish(result);
            }
            Hello::Pake {
                session_id,
                slot,
                ya,
            } => {
                let _ = tokio::time::timeout(
                    STREAM_TTL,
                    self.pake_inviter(&mut stream, &session_id, slot, peer, ya),
                )
                .await;
            }
        }
    }

    async fn admit_sas(
        self: &Arc<Self>,
        wire_id: &str,
        peer: PeerId,
        mutual: bool,
    ) -> Result<(SessionTask, Instant, watch::Receiver<Directive>)> {
        ensure!(
            self.discovery.mdns_enabled() && valid_id(wire_id),
            "nearby pairing is unavailable"
        );
        {
            let sessions = self.sessions()?;
            ensure!(
                sessions.discoverable.is_some(),
                "device is not discoverable"
            );
        }
        #[cfg(test)]
        let skip_mdns = self.allow_non_mdns_sas_for_tests.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let skip_mdns = false;
        if !skip_mdns {
            let on_lan = self
                .discovery
                .nearby_mdns_peers()
                .await?
                .into_iter()
                .any(|entry| entry.peer_id == peer);
            ensure!(on_lan, "peer is not visible on nearby Wi-Fi");
        }
        let mut sessions = self.sessions()?;
        ensure!(
            sessions.discoverable.is_some(),
            "device is not discoverable"
        );
        let local_id = session_id();
        let life = Lifetime::new(SAS_TTL);
        let mut session = Session::new(
            local_id.clone(),
            PairMode::Sas,
            PairRole::Responder,
            life,
            mutual,
        );
        session.identify_peer(peer);
        let stop = session.directive.subscribe();
        let (_, attempt_gen) = sessions.insert(session)?;
        let task = SessionTask::new(self.clone(), local_id, attempt_gen);
        Ok((task, life.deadline, stop))
    }

    async fn sas_confirm(
        &self,
        stream: &mut impl PairStream,
        exchange: SasExchange<'_>,
    ) -> Result<()> {
        let SasExchange {
            task,
            wire_id,
            peer,
            local_nonce,
            remote_nonce,
            mutual,
            role,
        } = exchange;
        let local = self.discovery.local_peer_id();
        let code = sas_code(local, &peer, &local_nonce, &remote_nonce, mutual);
        let mut decision = {
            let mut sessions = self.sessions()?;
            let session = task.session(&mut sessions)?;
            session.require_active()?;
            session.identify_peer(peer);
            session.info.sas_code = Some(code);
            session.set_state(PairState::AwaitingConfirm);
            session.directive.subscribe()
        };

        let (local_accept, remote_accept) = {
            let (mut reader, mut writer) = (&mut *stream).split();
            // Read the remote decision even while the local operator is comparing
            // digits, so a closed stream cannot wait for a second local decision.
            tokio::try_join!(
                async {
                    let Directive::Approve { accept_mutual } = *decision
                        .wait_for(|value| *value != Directive::Pending)
                        .await?
                    else {
                        return Err(PeerStopped(PairState::Cancelled).into());
                    };
                    send(&mut writer, &Frame::Confirm { accept_mutual }).await?;
                    Ok(accept_mutual)
                },
                async {
                    match receive_frame(&mut reader).await? {
                        Frame::Confirm { accept_mutual } => Ok(accept_mutual),
                        _ => bail!("expected remote SAS confirmation"),
                    }
                },
            )?
        };

        let (initiator, responder, initiator_nonce, responder_nonce, responder_accepts) = match role
        {
            PairRole::Initiator => (local, &peer, local_nonce, remote_nonce, remote_accept),
            PairRole::Responder => (&peer, local, remote_nonce, local_nonce, local_accept),
        };
        let granted = mutual && responder_accepts;
        let transcript = sas_transcript(
            wire_id,
            initiator,
            responder,
            &initiator_nonce,
            &responder_nonce,
            mutual,
            granted,
        );
        let issued = if role == PairRole::Initiator || granted {
            Some(self.consumer.sign_pair_grant(&peer, wire_id, &transcript)?)
        } else {
            None
        };
        // The first grant frame follows both human confirmations.
        send(
            stream,
            &Frame::Grant {
                approval: issued.clone(),
            },
        )
        .await?;
        let received = self
            .receive_grant(stream, wire_id, &peer, &transcript)
            .await?;
        ensure!(
            received.is_some() == (role == PairRole::Responder || granted),
            "unexpected SAS grant"
        );
        self.finish_exchange(
            stream,
            GrantExchange {
                task,
                wire_id,
                peer,
                role,
                transcript,
                issued,
                received,
            },
        )
        .await
    }

    async fn pake_inviter(
        self: &Arc<Self>,
        stream: &mut impl PairStream,
        id: &str,
        slot: u16,
        peer: PeerId,
        ya: [u8; 32],
    ) -> Result<()> {
        let secret = {
            let sessions = self.sessions()?;
            sessions
                .entries
                .get(id)
                .and_then(|entry| entry.secret.clone())
                .filter(|secret| secret.slot == slot)
        };
        let Some(secret) = secret else { return Ok(()) };
        let (y, yb) = ephemeral(&secret.generator)?;
        let context = PakeTranscript {
            slot,
            id,
            inviter: self.discovery.local_peer_id(),
            joiner: &peer,
            ya,
            yb,
            mutual: secret.mutual,
        };
        let keys = context.keys(shared_point(&y, &ya)?)?;
        send(
            stream,
            &Frame::PakeHello {
                yb,
                mutual_requested: secret.mutual,
            },
        )
        .await?;
        let Frame::Mac { tag } =
            tokio::time::timeout(HANDSHAKE_TTL, receive_frame(stream)).await??
        else {
            bail!("expected joiner confirmation")
        };

        let (guess, permit) = {
            let mut sessions = self.sessions()?;
            let guess = sessions.verify_joiner(id, &keys, &tag, peer);
            let permit = if guess == Guess::Accepted {
                let session = sessions.get_mut(id)?;
                Some((
                    session.life.deadline,
                    session.directive.subscribe(),
                    session.attempt_gen,
                ))
            } else {
                None
            };
            self.sync_handler(&mut sessions)?;
            (guess, permit)
        };
        let Some((deadline, stop, attempt_gen)) = permit else {
            let reason = match guess {
                Guess::Burned => Rejection::Burned,
                _ => Rejection::Failed,
            };
            send(stream, &Frame::Rejected { reason }).await?;
            return Ok(());
        };

        // No inviter proof or reusable approval exists before a valid joiner MAC.
        let task = SessionTask::new(self.clone(), id.to_owned(), attempt_gen);
        let result = run_session(deadline, stop, async {
            send(
                stream,
                &Frame::Mac {
                    tag: keys.inviter_mac(),
                },
            )
            .await?;
            let issued = self.consumer.sign_pair_grant(&peer, id, &keys.transcript)?;
            send(
                stream,
                &Frame::Grant {
                    approval: Some(issued.clone()),
                },
            )
            .await?;
            let received = self
                .receive_grant(stream, id, &peer, &keys.transcript)
                .await?;
            ensure!(
                received.is_none() || secret.mutual,
                "reciprocal grant was not offered"
            );
            self.finish_exchange(
                stream,
                GrantExchange {
                    task: &task,
                    wire_id: id,
                    peer,
                    role: PairRole::Responder,
                    transcript: keys.transcript,
                    issued: Some(issued),
                    received,
                },
            )
            .await
        })
        .await;
        task.finish(result);
        Ok(())
    }

    async fn pake_joiner(
        &self,
        stream: &mut impl PairStream,
        task: &SessionTask,
        peer: PeerId,
        code: &SpokenCode,
        accept_mutual: bool,
    ) -> Result<()> {
        let id = task.id.as_str();
        let (x, ya) = ephemeral(&code.generator(id))?;
        send(
            stream,
            &Hello::Pake {
                session_id: id.into(),
                slot: code.slot,
                ya,
            },
        )
        .await?;
        let Frame::PakeHello {
            yb,
            mutual_requested,
        } = receive_frame(stream).await?
        else {
            bail!("invalid PAKE response")
        };
        let context = PakeTranscript {
            slot: code.slot,
            id,
            inviter: &peer,
            joiner: self.discovery.local_peer_id(),
            ya,
            yb,
            mutual: mutual_requested,
        };
        let keys = context.keys(shared_point(&x, &yb)?)?;
        send(
            stream,
            &Frame::Mac {
                tag: keys.joiner_mac(),
            },
        )
        .await?;
        let Frame::Mac { tag } = receive_frame(stream).await? else {
            bail!("expected inviter confirmation")
        };
        ensure!(keys.verify_inviter(&tag), "invalid inviter confirmation");

        {
            let mut sessions = self.sessions()?;
            let session = task.session(&mut sessions)?;
            session.require_active()?;
            session.info.mutual_requested = mutual_requested;
            session.set_state(PairState::WaitingRemoteConfirm);
        }
        let received = self
            .receive_grant(stream, id, &peer, &keys.transcript)
            .await?;
        ensure!(received.is_some(), "inviter did not provide a grant");
        let issued = if mutual_requested && accept_mutual {
            Some(self.consumer.sign_pair_grant(&peer, id, &keys.transcript)?)
        } else {
            None
        };
        send(
            stream,
            &Frame::Grant {
                approval: issued.clone(),
            },
        )
        .await?;
        self.finish_exchange(
            stream,
            GrantExchange {
                task,
                wire_id: id,
                peer,
                role: PairRole::Initiator,
                transcript: keys.transcript,
                issued,
                received,
            },
        )
        .await
    }

    async fn receive_grant(
        &self,
        stream: &mut impl PairStream,
        id: &str,
        peer: &PeerId,
        transcript: &[u8; 32],
    ) -> Result<Option<Approval>> {
        let Frame::Grant { approval } = receive_frame(stream).await? else {
            bail!("expected signed pairing grant")
        };
        if let Some(approval) = &approval {
            self.consumer
                .verify_pair_grant(peer, id, transcript, approval)?;
        }
        Ok(approval)
    }

    async fn finish_exchange(
        &self,
        stream: &mut impl PairStream,
        exchange: GrantExchange<'_>,
    ) -> Result<()> {
        let GrantExchange {
            task,
            wire_id,
            peer,
            role,
            transcript,
            issued,
            received,
        } = exchange;
        // No local write until both peers have validated the proposed grants.
        // This also gives a cancellation during either confirmation a chance
        // to close the stream before the other peer attempts to commit.
        match role {
            PairRole::Initiator => {
                send(stream, &Frame::Ready).await?;
                ensure!(
                    matches!(receive_frame(stream).await?, Frame::Ready),
                    "peer did not validate the grants"
                );
                self.begin_commit(task)?;
                send(stream, &Frame::Commit).await?;
            }
            PairRole::Responder => {
                ensure!(
                    matches!(receive_frame(stream).await?, Frame::Ready),
                    "peer did not validate the grants"
                );
                send(stream, &Frame::Ready).await?;
                ensure!(
                    matches!(receive_frame(stream).await?, Frame::Commit),
                    "peer did not commit pairing"
                );
                self.begin_commit(task)?;
            }
        }
        // Both peers validated the grants. Persist before waiting for the final
        // acknowledgement so losing that frame cannot undo local enrollment.
        {
            let mut sessions = self.sessions()?;
            let session = task.session(&mut sessions)?;
            let mutual = issued.is_some() && received.is_some();
            self.consumer
                .complete_pair_grants(&peer, wire_id, &transcript, issued, received)?;
            session.info.mutual_granted = Some(mutual);
        }
        match role {
            PairRole::Initiator => ensure!(
                matches!(receive_frame(stream).await?, Frame::Commit),
                "peer did not commit pairing"
            ),
            PairRole::Responder => send(stream, &Frame::Commit).await?,
        }
        task.session(&mut *self.sessions()?)?
            .set_state(PairState::Completed);
        Ok(())
    }

    fn begin_commit(&self, task: &SessionTask) -> Result<()> {
        let mut sessions = self.sessions()?;
        let session = task.session(&mut sessions)?;
        session.require_active()?;
        session.directive.send_replace(Directive::Committing);
        Ok(())
    }
}

struct SessionTask {
    control: Arc<PairingControl>,
    id: String,
    attempt_gen: u64,
    armed: bool,
}

impl SessionTask {
    fn new(control: Arc<PairingControl>, id: String, attempt_gen: u64) -> Self {
        Self {
            control,
            id,
            attempt_gen,
            armed: true,
        }
    }

    fn session<'a>(&self, sessions: &'a mut Sessions) -> Result<&'a mut Session> {
        let session = sessions.get_mut(&self.id)?;
        ensure!(
            session.attempt_gen == self.attempt_gen,
            "pairing attempt was replaced"
        );
        Ok(session)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn finish(mut self, result: Result<()>) {
        let end = result
            .err()
            .and_then(|err| err.downcast::<PeerStopped>().ok())
            .map_or(PairState::Failed, |stop| stop.0);
        self.terminate(end);
    }

    fn terminate(&mut self, end: PairState) {
        if !self.armed {
            return;
        }
        self.disarm();
        if let Ok(mut sessions) = self.control.sessions() {
            if let Ok(session) = self.session(&mut sessions) {
                if !session.info.state.is_terminal() {
                    if session.info.mutual_granted.is_some() {
                        session.set_state(PairState::Failed);
                        session.info.message = "Connection dropped during final confirmation — check Peers to verify whether the other device finished pairing.".into();
                    } else {
                        session.set_state(end);
                    }
                }
            }
            let _ = self.control.sync_handler(&mut sessions);
        }
    }
}

impl Drop for SessionTask {
    fn drop(&mut self) {
        self.terminate(PairState::Failed);
    }
}

#[derive(Debug, thiserror::Error)]
#[error("pairing ended")]
struct PeerStopped(PairState);

async fn run_session(
    deadline: Instant,
    mut directive: watch::Receiver<Directive>,
    exchange: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::pin!(exchange);
    tokio::select! {
        biased;
        decision = directive.wait_for(|d| matches!(d, Directive::Committing | Directive::Stop)) => {
            if *decision? != Directive::Committing {
                return Err(PeerStopped(PairState::Cancelled).into());
            }
        }
        _ = tokio::time::sleep_until(deadline) => return Err(PeerStopped(PairState::Expired).into()),
        result = &mut exchange => return result,
    }
    // Once committed to enrollment, allow a bounded final exchange even if
    // the original confirmation window closes while the ACK is in flight.
    tokio::time::timeout(HANDSHAKE_TTL, exchange).await?
}

struct SasExchange<'a> {
    task: &'a SessionTask,
    wire_id: &'a str,
    peer: PeerId,
    local_nonce: [u8; 32],
    remote_nonce: [u8; 32],
    mutual: bool,
    role: PairRole,
}

struct GrantExchange<'a> {
    task: &'a SessionTask,
    wire_id: &'a str,
    peer: PeerId,
    role: PairRole,
    transcript: [u8; 32],
    issued: Option<Approval>,
    received: Option<Approval>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Hello {
    Sas {
        session_id: String,
        nonce_commitment: [u8; 32],
        mutual: bool,
    },
    Pake {
        session_id: String,
        slot: u16,
        ya: [u8; 32],
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Rejection {
    Failed,
    Burned,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    SasHello {
        session_id: String,
        nonce: [u8; 32],
    },
    SasReveal {
        session_id: String,
        nonce: [u8; 32],
    },
    Confirm {
        accept_mutual: bool,
    },
    PakeHello {
        yb: [u8; 32],
        mutual_requested: bool,
    },
    Mac {
        tag: [u8; 32],
    },
    Grant {
        approval: Option<Approval>,
    },
    Ready,
    Commit,
    Rejected {
        reason: Rejection,
    },
}

trait PairStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> PairStream for T {}

async fn send(stream: &mut (impl AsyncWrite + Unpin), message: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    Ok(write_pair_frame(stream, &bytes).await?)
}

async fn receive<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let bytes = read_pair_frame(stream).await?;
    // Avoid forwarding serde's representation of attacker-controlled fields.
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid pairing frame"))
}

async fn receive_frame(stream: &mut (impl AsyncRead + Unpin)) -> Result<Frame> {
    match receive(stream).await? {
        Frame::Rejected { reason } => Err(PeerStopped(match reason {
            Rejection::Failed => PairState::Failed,
            Rejection::Burned => PairState::Burned,
        })
        .into()),
        frame => Ok(frame),
    }
}

fn session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn valid_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn fingerprint(peer: &PeerId) -> Option<String> {
    let raw = issuer_fingerprint(&ed25519_pubkey_hex_for_peer(peer)?).ok()?;
    if raw.len() == 8 {
        Some(format!(
            "{}-{}",
            raw[..4].to_ascii_uppercase(),
            raw[4..].to_ascii_uppercase()
        ))
    } else {
        Some(raw.to_ascii_uppercase())
    }
}

fn device_label(peer: &PeerId) -> String {
    if let Some(fp) = fingerprint(peer) {
        return format!("LUCID · {fp}");
    }
    "LUCID".into()
}

fn update_lp<D: Digest>(hasher: &mut D, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).expect("pairing field fits in u32");
    hasher.update(len.to_be_bytes());
    hasher.update(bytes);
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn sas_commitment(wire_id: &str, initiator: &PeerId, nonce: &[u8; 32], mutual: bool) -> [u8; 32] {
    let mut hasher = Sha256::new();
    update_lp(&mut hasher, b"phase-pair-sas-commit-v1");
    update_lp(&mut hasher, wire_id.as_bytes());
    update_lp(&mut hasher, &initiator.to_bytes());
    update_lp(&mut hasher, nonce);
    hasher.update([u8::from(mutual)]);
    hasher.finalize().into()
}

fn sas_code(
    local: &PeerId,
    remote: &PeerId,
    local_nonce: &[u8; 32],
    remote_nonce: &[u8; 32],
    mutual: bool,
) -> String {
    let mut ids = [local.to_bytes(), remote.to_bytes()];
    ids.sort();
    let mut nonces = [local_nonce, remote_nonce];
    nonces.sort();
    let mut hasher = Sha256::new();
    update_lp(&mut hasher, b"phase-pair-sas-v1");
    update_lp(&mut hasher, &ids[0]);
    update_lp(&mut hasher, &ids[1]);
    update_lp(&mut hasher, nonces[0]);
    update_lp(&mut hasher, nonces[1]);
    hasher.update([u8::from(mutual)]);
    let digest = hasher.finalize();
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{number:06}")
}

fn sas_transcript(
    id: &str,
    initiator: &PeerId,
    responder: &PeerId,
    initiator_nonce: &[u8; 32],
    responder_nonce: &[u8; 32],
    mutual: bool,
    granted: bool,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    update_lp(&mut hasher, b"phase-pair-sas-approval-v1");
    update_lp(&mut hasher, id.as_bytes());
    update_lp(&mut hasher, &initiator.to_bytes());
    update_lp(&mut hasher, &responder.to_bytes());
    update_lp(&mut hasher, initiator_nonce);
    update_lp(&mut hasher, responder_nonce);
    hasher.update([u8::from(mutual), u8::from(granted)]);
    hasher.finalize().into()
}

struct SpokenCode {
    slot: u16,
    first: usize,
    second: usize,
}

impl SpokenCode {
    fn parse(raw: &str) -> Result<Self> {
        const ERROR: &str = "enter a three-digit slot and two spoken-code words";
        ensure!(raw.len() <= 64 && raw.is_ascii(), ERROR);
        let mut pieces = raw
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '-' | '_'))
            .filter(|part| !part.is_empty());
        let digits = pieces.next().context(ERROR)?;
        ensure!(
            digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit()),
            ERROR
        );
        let slot = digits
            .parse::<u16>()
            .ok()
            .filter(|slot| *slot >= 100)
            .context(ERROR)?;
        let mut word = || {
            pieces
                .next()
                .and_then(|word| {
                    SPOKEN_WORDS
                        .iter()
                        .position(|candidate| candidate.eq_ignore_ascii_case(word))
                })
                .context(ERROR)
        };
        let (first, second) = (word()?, word()?);
        ensure!(pieces.next().is_none(), ERROR);
        Ok(Self {
            slot,
            first,
            second,
        })
    }

    fn words(&self) -> String {
        format!("{}-{}", SPOKEN_WORDS[self.first], SPOKEN_WORDS[self.second])
    }

    fn display(&self) -> String {
        format!("{}-{}", self.slot, self.words())
    }

    fn generator(&self, id: &str) -> RistrettoPoint {
        let mut hasher = Sha512::new();
        update_lp(&mut hasher, b"phase-cpace-v1");
        update_lp(&mut hasher, &self.slot.to_be_bytes());
        update_lp(&mut hasher, id.as_bytes());
        update_lp(&mut hasher, self.words().as_bytes());
        RistrettoPoint::from_hash(hasher)
    }
}

pub fn normalize_spoken_code(raw: &str) -> Result<String> {
    Ok(SpokenCode::parse(raw)?.display())
}

fn os_random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("OS randomness unavailable"))?;
    Ok(bytes)
}

fn random_slot() -> Result<u16> {
    // Use rejection sampling to avoid modulo bias over the 900 slots.
    loop {
        let value = u16::from_be_bytes(os_random()?);
        if value < 64_800 {
            return Ok(100 + (value % 900));
        }
    }
}

fn ephemeral(generator: &RistrettoPoint) -> Result<(Scalar, [u8; 32])> {
    let scalar = Scalar::from_bytes_mod_order_wide(&os_random()?);
    let public = scalar * generator;
    ensure!(!public.is_identity(), "invalid ephemeral PAKE point");
    Ok((scalar, public.compress().to_bytes()))
}

fn shared_point(scalar: &Scalar, remote: &[u8; 32]) -> Result<[u8; 32]> {
    let point = CompressedRistretto(*remote)
        .decompress()
        .context("invalid PAKE point")?;
    ensure!(!point.is_identity(), "identity PAKE point");
    let shared = scalar * point;
    ensure!(!shared.is_identity(), "identity PAKE shared point");
    Ok(shared.compress().to_bytes())
}

struct PakeTranscript<'a> {
    slot: u16,
    id: &'a str,
    inviter: &'a PeerId,
    joiner: &'a PeerId,
    ya: [u8; 32],
    yb: [u8; 32],
    mutual: bool,
}

impl PakeTranscript<'_> {
    fn keys(&self, ikm: [u8; 32]) -> Result<PakeKeys> {
        let mut hasher = Sha256::new();
        update_lp(&mut hasher, b"phase-cpace-kdf-v1");
        update_lp(&mut hasher, &self.slot.to_be_bytes());
        update_lp(&mut hasher, self.id.as_bytes());
        update_lp(&mut hasher, &self.inviter.to_bytes());
        update_lp(&mut hasher, &self.joiner.to_bytes());
        update_lp(&mut hasher, &self.ya);
        update_lp(&mut hasher, &self.yb);
        hasher.update([u8::from(self.mutual)]);
        let transcript: [u8; 32] = hasher.finalize().into();
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), &ikm);
        let mut keys = PakeKeys {
            transcript,
            joiner: [0; 32],
            inviter: [0; 32],
        };
        hkdf.expand(b"k_mac_joiner", &mut keys.joiner)
            .map_err(|_| anyhow!("PAKE key derivation failed"))?;
        hkdf.expand(b"k_mac_inviter", &mut keys.inviter)
            .map_err(|_| anyhow!("PAKE key derivation failed"))?;
        Ok(keys)
    }
}

struct PakeKeys {
    transcript: [u8; 32],
    joiner: [u8; 32],
    inviter: [u8; 32],
}

impl PakeKeys {
    fn joiner_mac(&self) -> [u8; 32] {
        Self::mac(&self.joiner, b"joiner-confirm")
            .finalize()
            .into_bytes()
            .into()
    }
    fn inviter_mac(&self) -> [u8; 32] {
        Self::mac(&self.inviter, b"inviter-confirm")
            .finalize()
            .into_bytes()
            .into()
    }
    fn verify_joiner(&self, tag: &[u8; 32]) -> bool {
        Self::mac(&self.joiner, b"joiner-confirm")
            .verify_slice(tag)
            .is_ok()
    }
    fn verify_inviter(&self, tag: &[u8; 32]) -> bool {
        Self::mac(&self.inviter, b"inviter-confirm")
            .verify_slice(tag)
            .is_ok()
    }

    fn mac(key: &[u8; 32], purpose: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
        mac.update(purpose);
        mac
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SlotBody {
    slot: u16,
    session_id: String,
    inviter_peer_id: String,
    addrs: Vec<String>,
    expires_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingSlotRecord {
    body: SlotBody,
    signature: String,
}

struct VerifiedSlot {
    body: SlotBody,
    peer: PeerId,
    addrs: Vec<Multiaddr>,
}

fn slot_dht_key(slot: u16) -> Vec<u8> {
    format!("{PAIR_SLOT_DOMAIN}/{slot}").into_bytes()
}

fn verify_slot(record: &[u8], slot: u16) -> Result<VerifiedSlot> {
    let PairingSlotRecord { body, signature } = serde_json::from_slice(record)?;
    let now = unix_seconds();
    ensure!(
        body.slot == slot
            && valid_id(&body.session_id)
            && body.expires_at > now
            && body.expires_at <= now + SLOT_TTL + CLOCK_SKEW_SECS
            && body.addrs.len() <= MAX_SLOT_ADDRESSES,
        "invalid or expired pair slot"
    );
    let peer = body.inviter_peer_id.parse()?;
    let issuer = ed25519_pubkey_hex_for_peer(&peer).context("invalid pair-slot issuer")?;
    verify(&issuer, PAIR_SLOT_DOMAIN, &body, &signature)?;
    let addrs = body
        .addrs
        .iter()
        .map(|value| value.parse())
        .collect::<Result<_, _>>()?;
    Ok(VerifiedSlot { body, peer, addrs })
}

/// Common, short spoken words. Their positions are stable within this protocol.
pub const SPOKEN_WORDS: [&str; 1024] = [
    "abdomen", "acacia", "accent", "accord", "acorn", "acrobat", "acrylic", "action", "adobe",
    "adrift", "advice", "aerate", "affair", "affix", "afloat", "afraid", "agenda", "agile",
    "alarm", "album", "alcove", "alert", "alfalfa", "algebra", "alibi", "alive", "allegro",
    "almond", "alpaca", "alpine", "amber", "amble", "anchor", "ancient", "android", "angel",
    "angler", "animal", "ankle", "annual", "anvil", "apple", "apron", "archer", "arctic", "arena",
    "argon", "armor", "artist", "ashtray", "aspen", "aspirin", "atlas", "atom", "attic", "auburn",
    "aurora", "author", "avatar", "avocado", "axiom", "axis", "azalea", "azure", "bagel", "bakery",
    "balance", "balcony", "bale", "balloon", "bamboo", "bandage", "bandit", "banjo", "banner",
    "barge", "barley", "barrel", "basalt", "basket", "bassoon", "batch", "baton", "battery",
    "bayou", "bazaar", "beacon", "beaker", "bean", "beaver", "beetle", "begonia", "bellows",
    "belt", "bench", "birch", "biscuit", "bison", "bitmap", "blanket", "blast", "blimp", "blossom",
    "bobbin", "bobcat", "boiler", "bolero", "bonnet", "bonsai", "border", "bouquet", "boxer",
    "brace", "bracket", "bramble", "branch", "brass", "breeze", "brick", "broom", "broth",
    "brownie", "bubble", "buckle", "buffer", "bugle", "bulge", "bunny", "burner", "burrito",
    "butter", "button", "buzzard", "cabin", "cactus", "caddy", "cadence", "calf", "cameo",
    "camera", "camper", "campus", "candle", "candy", "canvas", "canyon", "caper", "capstan",
    "capsule", "captain", "carbon", "caribou", "carrot", "cartoon", "cascade", "cashew", "cask",
    "castle", "cattle", "cavern", "cedar", "celery", "cement", "census", "center", "ceramic",
    "chalk", "chamber", "chapel", "charmer", "cherry", "chess", "chili", "chimney", "chrome",
    "chuckle", "cider", "cinema", "circle", "circus", "citrus", "clang", "clasp", "clay",
    "cleaver", "cliff", "clinic", "clip", "cobalt", "cocoa", "coconut", "codex", "coffee", "comet",
    "comic", "compass", "conifer", "console", "consul", "copper", "coral", "cork", "cornet",
    "cosmos", "cougar", "county", "cousin", "cover", "cracker", "crayon", "cream", "creek",
    "crisp", "crocus", "crown", "crumpet", "crystal", "cubby", "cube", "cuckoo", "cumin",
    "cupcake", "curl", "curry", "cushion", "custard", "cutlass", "dagger", "dairy", "daisy",
    "damask", "dancer", "dapper", "dazzle", "debris", "decal", "decibel", "decimal", "deck",
    "defect", "deluxe", "denim", "dentist", "depot", "derby", "desert", "design", "diamond",
    "diesel", "digit", "diner", "dinghy", "diploma", "discus", "diver", "doctor", "dodge", "doll",
    "dolphin", "donkey", "donut", "doodle", "dragon", "drawl", "dredge", "drift", "drizzle",
    "drummer", "dryer", "duchess", "duet", "dungeon", "durian", "dusk", "dustpan", "eagle",
    "earwig", "eclair", "eclipse", "ecology", "editor", "effect", "elastic", "elder", "ember",
    "emerald", "empire", "enclave", "encore", "engine", "enigma", "epoxy", "equator", "eraser",
    "estate", "ether", "ethics", "event", "exhale", "export", "extra", "fable", "fabric", "falcon",
    "family", "famine", "fanfare", "farmer", "feather", "fennel", "ferret", "ferry", "feta",
    "fiber", "fiddle", "fiesta", "figment", "filter", "finch", "finger", "firefly", "firm",
    "fjord", "flake", "flannel", "flare", "flask", "fleece", "flight", "flint", "float", "flock",
    "floral", "florist", "flute", "folio", "fondue", "forest", "foster", "foxtrot", "fracas",
    "frame", "freckle", "fresco", "fringe", "frisbee", "frolic", "frost", "fungus", "funnel",
    "furnace", "fusion", "gadget", "galaxy", "gallon", "gallop", "gambit", "garden", "garlic",
    "garnet", "gasket", "gazelle", "geese", "gelatin", "gemini", "gentle", "gerbil", "geyser",
    "gibbon", "ginger", "giraffe", "glacier", "glade", "glance", "glass", "glaze", "gleam",
    "glide", "globe", "gloom", "glove", "goblet", "goblin", "goggles", "gold", "gondola", "goose",
    "gopher", "gorge", "gorilla", "granite", "grape", "gravel", "griddle", "griffin", "grotto",
    "grouper", "grub", "guava", "guilder", "guitar", "gumdrop", "gunwale", "guppy", "gutter",
    "gyro", "habitat", "haggis", "halibut", "hammock", "hamster", "harbor", "hardhat", "harmony",
    "harness", "harp", "hatchet", "hazel", "heath", "heather", "helicon", "helium", "helmet",
    "heron", "hickory", "hippo", "hobbit", "hockey", "holiday", "holly", "honey", "hornet",
    "horse", "hostel", "hubcap", "huddle", "humming", "hummus", "hurdle", "husk", "hybrid",
    "hyena", "hyssop", "iceberg", "icicle", "igloo", "iguana", "imago", "import", "index",
    "indigo", "infant", "inkpad", "inkwell", "insect", "insert", "iron", "island", "isotope",
    "ivory", "jacket", "jackpot", "jaguar", "jasmine", "javelin", "jawbone", "jaybird", "jelly",
    "jersey", "jetsam", "jewel", "jigsaw", "judo", "juggle", "jungle", "juniper", "juror", "kabob",
    "kazoo", "kelp", "keyhole", "keypad", "kimono", "kindle", "kinglet", "kiosk", "kitten",
    "knuckle", "koto", "krill", "kudzu", "kumquat", "ladder", "ladle", "lagoon", "lamb", "lantern",
    "larch", "lark", "larva", "laser", "lasso", "latch", "latent", "latte", "laurel", "lava",
    "ledger", "leek", "lemon", "lentil", "letter", "lettuce", "lever", "lichen", "lilac", "lily",
    "limber", "lime", "linden", "linen", "liner", "linnet", "lion", "llama", "lobster", "locket",
    "logbook", "logger", "logic", "lotus", "louver", "lozenge", "lumber", "lumen", "lunch",
    "lupin", "lychee", "lyric", "macaw", "mace", "macrame", "magma", "magpie", "mahjong",
    "mailbox", "mallet", "mallow", "mammal", "mammoth", "mandrel", "mantle", "maple", "marble",
    "marker", "market", "marmot", "maroon", "marsh", "mastiff", "matcha", "matrix", "meadow",
    "measure", "medal", "media", "melody", "memoir", "mentor", "merino", "merlin", "mesa", "metal",
    "meteor", "meter", "middle", "mile", "milk", "millet", "mimic", "mineral", "minnow", "miracle",
    "mirror", "mitten", "mixer", "mocha", "modem", "module", "monarch", "monsoon", "mortar",
    "mosaic", "moss", "motel", "motion", "motor", "mouse", "mullein", "mural", "museum", "musk",
    "mustard", "myrtle", "napkin", "nectar", "nickel", "nimble", "ninja", "noodle", "nordic",
    "nose", "notary", "nougat", "nuance", "nugget", "nutmeg", "nylon", "oasis", "oatcake",
    "oatmeal", "obelisk", "oboe", "ocean", "ochre", "octagon", "octopus", "office", "ogre",
    "olive", "omelet", "onion", "opal", "opera", "orbit", "orchid", "ore", "organ", "osprey",
    "ounce", "outpost", "oval", "oven", "oxide", "oyster", "paddle", "pagoda", "palm", "panda",
    "panel", "panther", "papaya", "paper", "parade", "parcel", "parquet", "parrot", "parsley",
    "parsnip", "partner", "pasta", "patch", "pebble", "pecan", "pelican", "pellet", "pendant",
    "penguin", "peony", "perch", "petal", "petrol", "pewter", "phantom", "phoenix", "photo",
    "piano", "picnic", "pigeon", "pilaf", "pillar", "pillow", "pilot", "pimento", "pincers",
    "pine", "pink", "piston", "pixel", "pizza", "planet", "plank", "plasma", "plate", "playpen",
    "plaza", "plover", "plugin", "plum", "plush", "pocket", "podium", "pollen", "polo", "poncho",
    "pond", "pony", "popcorn", "poplar", "pork", "portal", "postal", "potato", "pottery", "powder",
    "prairie", "prawn", "prism", "prowl", "prune", "puffin", "pulley", "puppet", "purple",
    "putter", "python", "quartz", "quasar", "quench", "quill", "quilt", "quota", "rabbit", "radar",
    "radish", "raft", "raglan", "ragtop", "raisin", "raku", "rambler", "ranch", "ranger", "rascal",
    "raven", "rebate", "recipe", "record", "redwood", "refresh", "refuge", "relay", "relic",
    "relish", "remora", "render", "resin", "revolt", "rhino", "rhubarb", "ribbon", "ricotta",
    "ridge", "riffle", "rigging", "roster", "roundup", "rowing", "rubber", "rubble", "rugrat",
    "rumble", "russet", "sable", "saddle", "safari", "saffron", "salmon", "salsa", "sample",
    "sandbar", "sapling", "satire", "saucer", "sauna", "savory", "saxhorn", "scallop", "scarlet",
    "schema", "scissor", "scooter", "scotch", "scout", "screech", "scroll", "scuba", "sculpt",
    "seagull", "seahawk", "sedan", "sesame", "shader", "shadow", "shampoo", "shawl", "sherbet",
    "shingle", "shiver", "shovel", "shrub", "shuffle", "sigma", "signet", "silica", "silken",
    "silver", "simmer", "simple", "singer", "sketch", "skillet", "skunk", "slate", "sled", "slink",
    "sloth", "slug", "smoker", "smooth", "snapper", "snorkel", "snowcap", "soap", "soccer",
    "sodium", "sorbet", "sorghum", "sparrow", "spigot", "spinach", "spindle", "spiral", "spleen",
    "splice", "sponge", "spool", "sprite", "spruce", "spud", "squash", "stadium", "stamen",
    "starchy", "starlet", "startle", "statue", "stencil", "stereo", "stirrup", "stoat", "stock",
    "stork", "strand", "straw", "streak", "strudel", "studio", "stump", "stylus", "subway",
    "summit", "sunbeam", "sundial", "sunset", "swallow", "swamp", "swan", "sweater", "switch",
    "swivel", "tackle", "taco", "taiga", "tambour", "tamper", "tandem", "tangle", "tanker",
    "tapioca", "tarmac", "tartan", "tater", "taverna", "teak", "teapot", "temple", "tendon",
    "tepee", "termite", "terrace", "terrain", "terrier", "tether", "thimble", "thunder", "thyroid",
    "tibia", "ticker", "tiger", "timber", "tinsel", "toaster", "tomato", "tomcat", "tonic",
    "topaz", "totem", "toucan", "towboat", "tracer", "trailer", "tram", "tramp", "treble",
    "trench", "trestle", "trident", "truffle", "trunk", "tuba", "tulip", "tumble", "tuna",
    "tundra", "tunic", "turban", "turkey", "turnip", "turnkey", "turtle", "twinge", "udder",
    "ukulele", "umami", "umber", "uncle", "unfold", "unicorn", "uniform", "union", "uplift",
    "urchin", "usher", "vacuum", "valet", "valley", "vanilla", "varmint", "vault", "vector",
    "venison", "veranda", "verbena", "verdant", "vermin", "vessel", "vestige", "vibrant", "violin",
    "viper", "visage", "visor", "vista", "vitriol", "vocal", "volcano", "vortex", "vulture",
    "waffle", "wagon", "walnut", "walrus", "wand", "warden", "wasabi", "washer", "water", "wattle",
    "weasel", "weather", "weaver", "wedge", "wetland", "whale", "whisk", "wick", "wicker",
    "widget", "wildcat", "willow", "wingnut", "winner", "winter", "wombat", "woodcut", "wool",
    "workout", "wrangle", "xenon", "xylem", "yacht", "yak", "yam", "yarrow", "yogurt", "yonder",
    "yurt", "zebra", "zephyr", "zigzag", "zinc", "zipper", "zodiac",
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Barrier;

    use phase_identity::NodeIdentity;
    use phase_net::{DiscoveryConfig, ReachabilityConfig};
    use tempfile::TempDir;

    use crate::registry::peer_id_from_ed25519_pubkey;
    use crate::PhaseNetDhtTransport;

    #[test]
    fn spoken_words_are_unique_short_lowercase_ascii() {
        assert_eq!(SPOKEN_WORDS.len(), 1024);
        let unique: HashSet<_> = SPOKEN_WORDS.into_iter().collect();
        assert_eq!(unique.len(), 1024);
        assert!(unique.iter().all(|word| {
            (3..=7).contains(&word.len()) && word.bytes().all(|byte| byte.is_ascii_lowercase())
        }));
    }

    #[test]
    fn spoken_code_normalization_checks_every_component() {
        assert_eq!(
            normalize_spoken_code(" 742-CORAL_Pine  ").unwrap(),
            "742-coral-pine"
        );
        assert_eq!(
            normalize_spoken_code("100 pine coral").unwrap(),
            "100-pine-coral"
        );
        assert_eq!(
            normalize_spoken_code("999_pine_pine").unwrap(),
            "999-pine-pine"
        );
        for invalid in [
            "099-coral-pine",
            "42-coral-pine",
            "1000-coral-pine",
            "742-coral",
            "742-coral-pine-acorn",
            "742-notaword-pine",
            "742-córál-pine",
            "https://phasebased.net/join#742-coral-pine",
        ] {
            assert!(normalize_spoken_code(invalid).is_err(), "{invalid}");
        }
    }

    fn test_peer() -> PeerId {
        peer_id_from_ed25519_pubkey(&NodeIdentity::generate().peer_id_bytes()).unwrap()
    }

    #[test]
    fn sas_is_deterministic_symmetric_and_grants_bind_roles() {
        use sha2::Digest as _;

        let alice = test_peer();
        let bob = test_peer();
        let a = [19; 32];
        let b = [71; 32];
        let digits = sas_code(&alice, &bob, &a, &b, true);
        assert_eq!(digits, sas_code(&alice, &bob, &a, &b, true));
        assert_eq!(digits, sas_code(&bob, &alice, &b, &a, true));
        assert_eq!(digits.len(), 6);
        assert!(digits.bytes().all(|byte| byte.is_ascii_digit()));
        // Compare against an independent length-prefixed calculation from the preimage.
        let (lower, upper) = if alice.to_bytes() < bob.to_bytes() {
            (alice, bob)
        } else {
            (bob, alice)
        };
        let lp = |bytes: &[u8]| {
            [
                &(u32::try_from(bytes.len()).unwrap()).to_be_bytes()[..],
                bytes,
            ]
            .concat()
        };
        let expected = sha2::Sha256::digest(
            [
                lp(b"phase-pair-sas-v1"),
                lp(&lower.to_bytes()),
                lp(&upper.to_bytes()),
                lp(&a),
                lp(&b),
                vec![1],
            ]
            .concat(),
        );
        let number = u32::from_be_bytes(expected[..4].try_into().unwrap()) % 1_000_000;
        assert_eq!(digits, format!("{number:06}"));
        assert_ne!(
            sas_commitment("session", &alice, &a, true),
            sas_commitment("session", &alice, &b, true),
        );
        assert_ne!(
            sas_commitment("session", &alice, &a, true),
            sas_commitment("session", &alice, &a, false),
        );
        let fp = fingerprint(&alice).unwrap();
        assert_eq!(fp.len(), 9);
        assert_eq!(fp.as_bytes()[4], b'-');
        assert_eq!(device_label(&alice), format!("LUCID · {fp}"));
        assert_ne!(
            sas_transcript("session", &alice, &bob, &a, &b, true, true),
            sas_transcript("session", &bob, &alice, &b, &a, true, true),
        );
        assert_ne!(
            sas_transcript("session", &alice, &bob, &a, &b, true, true),
            sas_transcript("session", &alice, &bob, &a, &b, true, false),
        );
    }

    #[test]
    fn cpace_confirmations_are_password_transcript_and_role_bound() {
        let correct = SpokenCode::parse("742-coral-pine").unwrap();
        let wrong = SpokenCode::parse("742-pine-coral").unwrap();
        let id = session_id();
        let g = correct.generator(&id);
        let joiner = test_peer();
        let inviter = test_peer();
        let (x, ya) = ephemeral(&g).unwrap();
        let (y, yb) = ephemeral(&g).unwrap();
        let local = shared_point(&x, &yb).unwrap();
        let remote = shared_point(&y, &ya).unwrap();
        assert_eq!(local, remote);

        let mut context = PakeTranscript {
            slot: correct.slot,
            id: &id,
            inviter: &inviter,
            joiner: &joiner,
            ya,
            yb,
            mutual: true,
        };
        let left = context.keys(local).unwrap();
        let right = context.keys(remote).unwrap();
        assert!(left.verify_inviter(&right.inviter_mac()));
        assert!(right.verify_joiner(&left.joiner_mac()));
        assert!(!left.verify_inviter(&right.joiner_mac()));
        assert!(!left.verify_joiner(&right.inviter_mac()));

        let (wrong_x, wrong_ya) = ephemeral(&wrong.generator(&id)).unwrap();
        context.ya = wrong_ya;
        let wrong_joiner = context.keys(shared_point(&wrong_x, &yb).unwrap()).unwrap();
        let correct_inviter = context.keys(shared_point(&y, &wrong_ya).unwrap()).unwrap();
        assert!(!correct_inviter.verify_joiner(&wrong_joiner.joiner_mac()));

        context.ya = ya;
        context.mutual = false;
        assert!(!context
            .keys(local)
            .unwrap()
            .verify_joiner(&left.joiner_mac()));
        context.mutual = true;
        std::mem::swap(&mut context.joiner, &mut context.inviter);
        assert!(!context
            .keys(local)
            .unwrap()
            .verify_joiner(&left.joiner_mac()));
        std::mem::swap(&mut context.joiner, &mut context.inviter);
        std::mem::swap(&mut context.ya, &mut context.yb);
        assert!(!context
            .keys(local)
            .unwrap()
            .verify_inviter(&left.inviter_mac()));
    }

    #[test]
    fn cpace_rejects_invalid_identity_and_zero_shared_points() {
        assert!(shared_point(&Scalar::ONE, &[0; 32]).is_err());
        assert!(shared_point(&Scalar::ONE, &[255; 32]).is_err());
        let point = SpokenCode::parse("742-coral-pine")
            .unwrap()
            .generator(&session_id());
        assert!(shared_point(&Scalar::ZERO, &point.compress().to_bytes()).is_err());
    }

    #[test]
    fn concurrent_wrong_cpace_guesses_burn_exactly_three_attempts() {
        let id = session_id();
        let code = SpokenCode::parse("742-coral-pine").unwrap();
        let generator = code.generator(&id);
        let peer = test_peer();
        let mut session = Session::new(
            id.clone(),
            PairMode::Pake,
            PairRole::Responder,
            Lifetime::new(SLOT_TTL),
            true,
        );
        session.secret = Some(CodeSecret {
            slot: code.slot,
            generator,
            mutual: true,
        });
        session.info.attempts_remaining = Some(MAX_ATTEMPTS);
        session.info.code = Some(code.display());
        let mut sessions = Sessions::default();
        sessions.insert(session).unwrap();
        let sessions = Mutex::new(sessions);
        let keys = PakeKeys {
            transcript: [0; 32],
            joiner: [17; 32],
            inviter: [19; 32],
        };
        let mut wrong = keys.joiner_mac();
        wrong[0] ^= 1;
        let gate = Barrier::new(24);
        let guesses = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..24)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        sessions
                            .lock()
                            .unwrap()
                            .verify_joiner(&id, &keys, &wrong, peer)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            guesses
                .iter()
                .filter(|&&guess| guess == Guess::Wrong)
                .count(),
            2
        );
        assert_eq!(
            guesses
                .iter()
                .filter(|&&guess| guess == Guess::Burned)
                .count(),
            1
        );
        assert_eq!(
            guesses
                .iter()
                .filter(|&&guess| guess == Guess::Closed)
                .count(),
            21
        );
        let mut sessions = sessions.into_inner().unwrap();
        let entry = sessions.get_mut(&id).unwrap();
        assert_eq!(entry.info.state, PairState::Burned);
        assert_eq!(entry.info.attempts_remaining, Some(0));
        assert!(entry.secret.is_none() && entry.info.code.is_none());
        assert_eq!(
            sessions.verify_joiner(&id, &keys, &keys.joiner_mac(), peer),
            Guess::Closed
        );
    }

    struct Node {
        control: Arc<PairingControl>,
        policy: Arc<PolicyEngine>,
        consumer: Arc<ConsumerControl>,
        discovery: Arc<Discovery>,
        ledger: std::path::PathBuf,
        _temp: TempDir,
    }

    impl Node {
        fn new(reachability: ReachabilityConfig) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let identity = NodeIdentity::generate();
            let discovery = Arc::new(
                Discovery::new_with_reachability(
                    DiscoveryConfig {
                        identity: Some(identity.clone()),
                        bootstrap_peers: Vec::new(),
                        ..DiscoveryConfig::default()
                    },
                    reachability,
                )
                .unwrap(),
            );
            let policy = Arc::new(PolicyEngine::new_for_tests(
                Default::default(),
                Default::default(),
            ));
            let ledger = temp.path().join("grants.json");
            let consumer = ConsumerControl::open(
                identity,
                Arc::new(PhaseNetDhtTransport::new(discovery.clone())),
                policy.clone(),
                ledger.clone(),
                temp.path().join("control.token"),
            )
            .unwrap();
            let control = PairingControl::new(discovery.clone(), consumer.clone());
            Self {
                control,
                policy,
                consumer,
                discovery,
                ledger,
                _temp: temp,
            }
        }

        fn peer(&self) -> PeerId {
            *self.discovery.local_peer_id()
        }

        fn direction(&self, other: &Node) -> &'static str {
            self.consumer
                .peer_enrollment_direction(&other.peer(), &self.policy)
        }

        async fn discoverable(&self, armed: bool) -> NearbyPeers {
            self.control
                .list_nearby(Some(armed), &self.policy, false)
                .await
                .unwrap()
        }
    }

    async fn listen(node: &Node) -> Multiaddr {
        node.discovery.listen("/ip4/127.0.0.1/tcp/0").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(addr) = node
                    .discovery
                    .listen_addrs()
                    .await
                    .unwrap()
                    .into_iter()
                    .next()
                {
                    return addr;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("loopback listener available")
    }

    async fn wait_session(
        node: &Node,
        id: &str,
        predicate: impl Fn(PairState) -> bool,
    ) -> PairSessionInfo {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(session) = node
                    .control
                    .pending()
                    .unwrap()
                    .into_iter()
                    .find(|session| session.session_id == id && predicate(session.state))
                {
                    return session;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("session reaches expected state")
    }

    #[derive(Clone, Copy)]
    enum NearbyOutcome {
        Mutual,
        OneWay,
        Cancel,
    }

    async fn sas_round_trip(outcome: NearbyOutcome) {
        let initiator = Node::new(ReachabilityConfig::default());
        let responder = Node::new(ReachabilityConfig::default());
        responder
            .control
            .allow_non_mdns_sas_for_tests
            .store(true, Ordering::Relaxed);
        let addr = listen(&responder).await;
        assert!(responder
            .discoverable(true)
            .await
            .discoverable_until
            .is_some());
        let info = initiator
            .control
            .start_sas(responder.peer(), vec![addr], true)
            .unwrap();
        let a_id = info.session_id.clone();
        let a = wait_session(&initiator, &a_id, |state| {
            state == PairState::AwaitingConfirm
        })
        .await;
        let b = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(session) = responder.control.pending().unwrap().into_iter().find(|s| {
                    s.mode == PairMode::Sas
                        && s.role == PairRole::Responder
                        && s.state == PairState::AwaitingConfirm
                }) {
                    return session;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("responder enters awaiting_confirm");
        let b_id = b.session_id.clone();
        // L4: responder uses its own local session id, not the initiator-chosen wire id.
        assert_ne!(a_id, b_id);
        assert!(a.sas_code.is_some());
        assert_eq!(a.sas_code, b.sas_code);
        initiator.control.confirm(&a_id, true, true).unwrap();
        assert_eq!(initiator.direction(&responder), "none");
        assert_eq!(responder.direction(&initiator), "none");
        let approve = !matches!(outcome, NearbyOutcome::Cancel);
        let mutual = matches!(outcome, NearbyOutcome::Mutual);
        responder.control.confirm(&b_id, approve, mutual).unwrap();
        let (a, b) = tokio::join!(
            wait_session(&initiator, &a_id, PairState::is_terminal),
            wait_session(&responder, &b_id, PairState::is_terminal),
        );
        if !approve {
            assert_ne!(a.state, PairState::Completed);
            assert_eq!(b.state, PairState::Cancelled);
            assert!(!initiator.ledger.exists());
            assert!(!responder.ledger.exists());
            assert!(initiator.consumer.recent_joins().is_empty());
            assert!(responder.consumer.recent_joins().is_empty());
            return;
        }
        assert_eq!(a.state, PairState::Completed);
        assert_eq!(b.state, PairState::Completed);
        assert_eq!(a.mutual_granted, Some(mutual));
        assert_eq!(b.mutual_granted, Some(mutual));
        assert_eq!(
            initiator.direction(&responder),
            if mutual { "mutual" } else { "inbound_only" }
        );
        assert_eq!(
            responder.direction(&initiator),
            if mutual { "mutual" } else { "outbound_only" }
        );
        assert_eq!(initiator.consumer.recent_joins()[0].mutual, mutual);
        assert_eq!(responder.consumer.recent_joins()[0].mutual, mutual);
        assert!(initiator.ledger.exists() && responder.ledger.exists());
    }

    #[tokio::test]
    async fn nearby_sas_both_approve_mutual_grants() {
        sas_round_trip(NearbyOutcome::Mutual).await;
    }

    #[tokio::test]
    async fn nearby_sas_declining_mutual_is_one_way() {
        sas_round_trip(NearbyOutcome::OneWay).await;
    }

    #[tokio::test]
    async fn nearby_sas_cancellation_keeps_both_ledgers_empty() {
        sas_round_trip(NearbyOutcome::Cancel).await;
    }

    #[tokio::test]
    async fn nearby_sas_drops_unarmed_and_disarmed_streams() {
        let initiator = Node::new(ReachabilityConfig::default());
        let responder = Node::new(ReachabilityConfig::default());
        let addr = listen(&responder).await;
        for disarm in [false, true] {
            if disarm {
                assert!(responder
                    .discoverable(true)
                    .await
                    .discoverable_until
                    .is_some());
                assert!(responder
                    .discoverable(false)
                    .await
                    .discoverable_until
                    .is_none());
            }
            let mut stream = initiator
                .discovery
                .open_pair_stream(responder.peer(), vec![addr.clone()])
                .await
                .unwrap();
            let mut byte = [0];
            let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
                .await
                .unwrap();
            assert_eq!(result.unwrap(), 0);
            assert!(responder.control.pending().unwrap().is_empty());
        }
        assert!(!responder.ledger.exists());
    }

    #[tokio::test]
    async fn nearby_sas_fails_closed_with_mdns_disabled() {
        let node = Node::new(ReachabilityConfig {
            outbound_only: true,
            ..ReachabilityConfig::default()
        });
        for (tor, reason) in [(false, "outbound_only"), (true, "tor_mode")] {
            let nearby = node
                .control
                .list_nearby(Some(true), &node.policy, tor)
                .await
                .unwrap();
            assert!(!nearby.available);
            assert_eq!(nearby.reason, Some(reason));
            assert!(nearby.discoverable_until.is_none() && nearby.peers.is_empty());
            assert!(node
                .control
                .admit_sas(&session_id(), test_peer(), true)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn nearby_sas_rejects_non_mdns_peer_even_when_discoverable() {
        let attacker = Node::new(ReachabilityConfig::default());
        let victim = Node::new(ReachabilityConfig::default());
        let addr = listen(&victim).await;
        assert!(victim.discoverable(true).await.discoverable_until.is_some());
        // Attacker did not announce via mDNS, so victim must refuse even while discoverable.
        assert!(victim
            .control
            .admit_sas(&session_id(), attacker.peer(), true)
            .await
            .is_err());
        let mut stream = attacker
            .discovery
            .open_pair_stream(victim.peer(), vec![addr])
            .await
            .unwrap();
        let fake_nonce = [42_u8; 32];
        let wire_id = session_id();
        send(
            &mut stream,
            &Hello::Sas {
                session_id: wire_id.clone(),
                nonce_commitment: sas_commitment(&wire_id, &attacker.peer(), &fake_nonce, true),
                mutual: true,
            },
        )
        .await
        .unwrap();
        let mut byte = [0];
        let res = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
            .await
            .unwrap();
        assert_eq!(res.unwrap(), 0);
        assert!(victim.control.pending().unwrap().is_empty());
    }

    #[tokio::test]
    async fn nearby_sas_rejects_mismatched_nonce_reveal_before_confirm() {
        let attacker = Node::new(ReachabilityConfig::default());
        let responder = Node::new(ReachabilityConfig::default());
        responder
            .control
            .allow_non_mdns_sas_for_tests
            .store(true, Ordering::Relaxed);
        let addr = listen(&responder).await;
        assert!(responder
            .discoverable(true)
            .await
            .discoverable_until
            .is_some());
        let mut stream = attacker
            .discovery
            .open_pair_stream(responder.peer(), vec![addr])
            .await
            .unwrap();
        let wire_id = session_id();
        let committed_nonce = [11_u8; 32];
        let different_nonce = [99_u8; 32];
        send(
            &mut stream,
            &Hello::Sas {
                session_id: wire_id.clone(),
                nonce_commitment: sas_commitment(
                    &wire_id,
                    &attacker.peer(),
                    &committed_nonce,
                    true,
                ),
                mutual: true,
            },
        )
        .await
        .unwrap();
        let Frame::SasHello {
            session_id: sid, ..
        } = receive_frame(&mut stream).await.unwrap()
        else {
            panic!("expected SasHello");
        };
        assert_eq!(sid, wire_id);
        // Attempt to grind / reveal a different nonce than committed.
        send(
            &mut stream,
            &Frame::SasReveal {
                session_id: wire_id,
                nonce: different_nonce,
            },
        )
        .await
        .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(session) = responder.control.pending().unwrap().into_iter().next() {
                    if session.state.is_terminal() {
                        return session;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("responder terminates on commitment mismatch");
        assert_eq!(ended.state, PairState::Failed);
        assert!(ended.sas_code.is_none());
        assert!(!responder.ledger.exists());
    }

    #[tokio::test]
    async fn stale_spoken_code_task_cannot_terminate_retry() {
        let node = Node::new(ReachabilityConfig::default());
        let id = session_id();
        let attempt = || {
            Session::new(
                id.clone(),
                PairMode::Pake,
                PairRole::Initiator,
                Lifetime::new(SAS_TTL),
                false,
            )
        };
        let (_, first) = node.control.sessions().unwrap().insert(attempt()).unwrap();
        let stale = SessionTask::new(node.control.clone(), id.clone(), first);
        node.control.cancel(&id).unwrap();
        let (_, retry) = {
            let mut sessions = node.control.sessions().unwrap();
            sessions.entries.remove(&id);
            sessions.insert(attempt()).unwrap()
        };
        assert!(retry > first);
        assert!(node.control.begin_commit(&stale).is_err());
        drop(stale);
        let sessions = node.control.sessions().unwrap();
        let current = &sessions.entries[&id];
        assert_eq!(current.attempt_gen, retry);
        assert_eq!(current.info.state, PairState::WaitingPeer);
        assert!(*current.directive.borrow() == Directive::Pending);
    }

    #[tokio::test(start_paused = true)]
    async fn commit_survives_session_deadline_and_pending_poll() {
        let node = Node::new(ReachabilityConfig::default());
        let id = session_id();
        let life = Lifetime::new(1);
        let entry = Session::new(id.clone(), PairMode::Pake, PairRole::Initiator, life, true);
        let stop = entry.directive.subscribe();
        let (_, generation) = node.control.sessions().unwrap().insert(entry).unwrap();
        let task = SessionTask::new(node.control.clone(), id.clone(), generation);
        run_session(life.deadline, stop, async {
            node.control.begin_commit(&task)?;
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(!node.control.pending()?[0].state.is_terminal());
            assert!(node.control.cancel(&id).is_err());
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lost_commit_ack_preserves_local_grant_and_reports_uncertainty() {
        let inviter = Node::new(ReachabilityConfig::default());
        let joiner = Node::new(ReachabilityConfig::default());
        let id = session_id();
        let life = Lifetime::new(SAS_TTL);
        let entry = Session::new(id.clone(), PairMode::Pake, PairRole::Initiator, life, false);
        let stop = entry.directive.subscribe();
        let (_, generation) = joiner.control.sessions().unwrap().insert(entry).unwrap();
        let task = SessionTask::new(joiner.control.clone(), id.clone(), generation);
        let transcript = [33; 32];
        let grant = inviter
            .consumer
            .sign_pair_grant(&joiner.peer(), &id, &transcript)
            .unwrap();
        let exchange = GrantExchange {
            task: &task,
            wire_id: &id,
            peer: inviter.peer(),
            role: PairRole::Initiator,
            transcript,
            issued: None,
            received: Some(grant),
        };
        // The initiator overwrites the first Ready, reads the second, writes
        // Commit, then encounters EOF instead of the responder's final ACK.
        let mut stream = futures::io::Cursor::new(Vec::new());
        send(&mut stream, &Frame::Ready).await.unwrap();
        send(&mut stream, &Frame::Ready).await.unwrap();
        stream.set_position(0);
        let result = run_session(
            life.deadline,
            stop,
            joiner.control.finish_exchange(&mut stream, exchange),
        )
        .await;
        assert!(result.is_err());
        task.finish(result);
        let info = joiner.control.pending().unwrap().pop().unwrap();
        assert_eq!(info.state, PairState::Failed);
        assert_eq!(info.message, "Connection dropped during final confirmation — check Peers to verify whether the other device finished pairing.");
        assert_eq!(info.mutual_granted, Some(false));
        assert_eq!(joiner.direction(&inviter), "outbound_only");
        assert_eq!(joiner.consumer.recent_joins().len(), 1);
    }

    #[test]
    fn terminal_sessions_prune_after_retention_window() {
        let mut sessions = Sessions::default();
        let mut entry = Session::new(
            session_id(),
            PairMode::Sas,
            PairRole::Initiator,
            Lifetime::new(SAS_TTL),
            true,
        );
        entry.set_state(PairState::Completed);
        entry.ended_at = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(TERMINAL_RETENTION_SECS + 1))
                .unwrap(),
        );
        sessions.insert(entry).unwrap();
        assert_eq!(sessions.entries.len(), 1);
        sessions.expire();
        assert!(sessions.entries.is_empty());
    }

    async fn pake_nodes() -> (Node, Node) {
        let inviter = Node::new(ReachabilityConfig::default());
        let joiner = Node::new(ReachabilityConfig::default());
        let addr = listen(&inviter).await;
        // Phase admits loopback Kademlia routes for local-only listeners.
        listen(&joiner).await;
        joiner
            .discovery
            .dial_peer(&format!("{addr}/p2p/{}", inviter.peer()))
            .await
            .unwrap();
        // Identify feeds the concrete loopback addresses into Kademlia.
        // A Noise connection alone does not establish a DHT route.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let a = inviter.discovery.reachability_snapshot().await.unwrap();
                let b = joiner.discovery.reachability_snapshot().await.unwrap();
                if !a.observed_addresses.is_empty() && !b.observed_addresses.is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("real loopback Identify exchange");
        (inviter, joiner)
    }

    #[tokio::test]
    async fn spoken_pake_publishes_only_pointer_and_both_peers_enroll() {
        let (inviter, joiner) = pake_nodes().await;
        let invite = inviter.control.create_pair_code(true).await.unwrap();
        let code = invite.code.as_deref().unwrap();
        let slot = SpokenCode::parse(code).unwrap().slot;
        let records = joiner
            .discovery
            .get_kad_record(slot_dht_key(slot))
            .await
            .unwrap();
        let record = records
            .iter()
            .find(|value| verify_slot(value, slot).is_ok())
            .expect("signed DHT pointer");
        let json: serde_json::Value = serde_json::from_slice(record).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 2);
        let keys: HashSet<_> = json["body"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            HashSet::from([
                "slot",
                "session_id",
                "inviter_peer_id",
                "addrs",
                "expires_at"
            ])
        );
        let joined = joiner.control.join_pair_code(code, true).await.unwrap();
        assert_eq!(invite.session_id, joined.session_id);
        let (a, b) = tokio::join!(
            wait_session(&inviter, &invite.session_id, PairState::is_terminal),
            wait_session(&joiner, &invite.session_id, PairState::is_terminal),
        );
        assert_eq!(a.state, PairState::Completed);
        assert_eq!(b.state, PairState::Completed);
        assert!(a.code.is_none() && b.code.is_none());
        assert_eq!(a.mutual_granted, Some(true));
        assert_eq!(b.mutual_granted, Some(true));
        assert_eq!(inviter.direction(&joiner), "mutual");
        assert_eq!(joiner.direction(&inviter), "mutual");
        assert_eq!(inviter.consumer.recent_joins().len(), 1);
        assert_eq!(joiner.consumer.recent_joins().len(), 1);
    }

    #[tokio::test]
    async fn three_wrong_pake_codes_burn_slot_and_correct_code_is_refused() {
        let (inviter, joiner) = pake_nodes().await;
        let invite = inviter.control.create_pair_code(true).await.unwrap();
        let code = invite.code.as_deref().unwrap();
        let mut wrong = SpokenCode::parse(code).unwrap();
        wrong.first = (wrong.first + 1) % SPOKEN_WORDS.len();
        for attempt in 1..=MAX_ATTEMPTS {
            let joined = joiner
                .control
                .join_pair_code(&wrong.display(), true)
                .await
                .unwrap();
            let finished = wait_session(&joiner, &joined.session_id, PairState::is_terminal).await;
            assert_eq!(
                finished.state,
                if attempt == MAX_ATTEMPTS {
                    PairState::Burned
                } else {
                    PairState::Failed
                }
            );
            let sessions = inviter.control.pending().unwrap();
            assert_eq!(sessions[0].attempts_remaining, Some(MAX_ATTEMPTS - attempt));
        }
        let burn = wait_session(&inviter, &invite.session_id, PairState::is_terminal).await;
        assert_eq!(burn.state, PairState::Burned);
        assert!(burn.code.is_none());
        // The consumed code remains unacceptable even to a fresh local
        // coordinator with no cached failure state.
        let fresh = PairingControl::new(joiner.discovery.clone(), joiner.consumer.clone());
        let attempt = fresh.join_pair_code(code, true).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = fresh.pending().unwrap().pop().unwrap();
                if status.state.is_terminal() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result.session_id, attempt.session_id);
        assert_eq!(result.state, PairState::Failed);
        assert!(!inviter.ledger.exists() && !joiner.ledger.exists());
    }

    #[tokio::test]
    async fn list_nearby_reports_local_label_when_available_and_unavailable() {
        let node = Node::new(ReachabilityConfig::default());
        let expected = device_label(&node.peer());
        let available = node
            .control
            .list_nearby(Some(false), &node.policy, false)
            .await
            .unwrap();
        assert!(available.available);
        assert_eq!(available.local_label, expected);

        let isolated = Node::new(ReachabilityConfig {
            outbound_only: true,
            ..ReachabilityConfig::default()
        });
        let isolated_expected = device_label(&isolated.peer());
        let unavailable = isolated
            .control
            .list_nearby(None, &isolated.policy, false)
            .await
            .unwrap();
        assert!(!unavailable.available);
        assert_eq!(unavailable.local_label, isolated_expected);
    }
}
