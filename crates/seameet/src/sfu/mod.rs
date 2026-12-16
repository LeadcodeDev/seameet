//! Selective forwarding unit behind `SeaMeetServer`.
//!
//! One UDP socket serves every participant: `media::udp_reader` routes each
//! datagram to the media task of the `Rtc` that accepts it, and each media
//! task (`media::run_media`) forwards the RTP it receives to the other
//! participants of its room, announcing per-source mids with `source_routed`.
//! [`SfuServer`] implements the signaling hooks that create those tasks.

mod counters;
mod ice_filter;
pub mod media;
mod speaker;
pub(crate) mod tap;

pub use media::{PeerCmd, Peers, RouteTable, SfuPeer};

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::domain::ParticipantId;
use crate::signaling::engine::{
    broadcast_room_status, clip, SignalingHooks, SignalingState, WsSink,
};
use crate::signaling::SdpMessage;
use counters::Counters;
use media::*;
use speaker::{run_election, RoomSpeakers};
use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::net::Protocol;
use str0m::{Candidate, Output, RtcConfig};
use tap::{room_tap, TapRegistry};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, RwLock};
use tracing::{debug, error, info, warn};

// ── Configuration ─────────────────────────────────────────────────────

/// Media socket and ICE candidate addresses. Every address comes from this
/// configuration: the SFU reads no environment variable and probes no host.
pub struct SfuConfig {
    pub udp_port: u16,
    /// Address the UDP media socket binds to. Default: `0.0.0.0`.
    pub udp_bind_ip: std::net::IpAddr,
    /// Local address advertised as the host candidate and expected as the
    /// destination of incoming media. Default: `udp_bind_ip` when it is a
    /// specific address, otherwise `127.0.0.1`, which only works for clients
    /// on the same machine.
    pub host_ip: Option<std::net::IpAddr>,
    /// Address advertised as an extra candidate, for a server behind NAT.
    pub public_ip: Option<std::net::IpAddr>,
    pub bwe_kbps: Option<u32>,
    pub allow_private_ice_candidates: bool,
    pub udp_recv_buffer_size: Option<usize>,
    pub udp_send_buffer_size: Option<usize>,
}

impl Default for SfuConfig {
    fn default() -> Self {
        Self {
            udp_port: 10000,
            udp_bind_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            host_ip: None,
            public_ip: None,
            bwe_kbps: None,
            allow_private_ice_candidates: false,
            udp_recv_buffer_size: None,
            udp_send_buffer_size: None,
        }
    }
}

impl SfuConfig {
    /// The host candidate address resolved from the configuration.
    pub fn resolved_host_ip(&self) -> std::net::IpAddr {
        self.host_ip
            .unwrap_or(if self.udp_bind_ip.is_unspecified() {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                self.udp_bind_ip
            })
    }
}

// ── Internal types ────────────────────────────────────────────────────

struct RoomState {
    peers: Peers,
    speakers: Arc<RoomSpeakers>,
}

impl RoomState {
    fn new() -> Self {
        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
            speakers: Arc::default(),
        }
    }
}

type Rooms = Arc<RwLock<HashMap<String, RoomState>>>;

/// Per-connection state keyed by participant ID.
struct PeerSession {
    has_media_task: bool,
    current_room_id: Option<String>,
    remote_candidates: HashSet<SocketAddr>,
}

type Sessions = Arc<RwLock<HashMap<ParticipantId, PeerSession>>>;

// ── SfuServer ─────────────────────────────────────────────────────────

pub struct SfuServer {
    rooms: Rooms,
    /// Global peers map used by the UDP reader for STUN routing.
    /// Kept in sync with per-room peers.
    all_peers: Peers,
    socket: Arc<UdpSocket>,
    routes: RouteTable,
    udp_local_addr: SocketAddr,
    sessions: Sessions,
    /// Monotonic counter for SfuPeer generations (reconnection detection).
    next_peer_gen: std::sync::atomic::AtomicU64,
    /// Optional BWE override from SfuConfig (kbps).
    bwe_kbps: Option<u32>,
    host_ip: std::net::IpAddr,
    public_ip: Option<std::net::IpAddr>,
    allow_private_ice: bool,
    reader_abort: tokio::task::AbortHandle,
    /// Set to true when the UDP reader ends without being asked to.
    reader_stopped: watch::Sender<bool>,
    media_tasks: std::sync::Mutex<tokio::task::JoinSet<()>>,
    taps: TapRegistry,
    signaling: Arc<RwLock<SignalingState>>,
    counters: Arc<Counters>,
}

/// Reports a UDP reader that ended on its own: every room loses its media
/// when it does. A reader aborted by `shutdown` is not reported.
fn watch_reader(reader: tokio::task::JoinHandle<()>, stopped: watch::Sender<bool>) {
    tokio::spawn(async move {
        match reader.await {
            Err(e) if e.is_cancelled() => return,
            Err(e) => error!(error = %e, "UDP reader panicked, media is down for every room"),
            Ok(()) => error!("UDP reader returned, media is down for every room"),
        }
        stopped.send_replace(true);
    });
}

fn log_task_panic(ended: Result<(), tokio::task::JoinError>) {
    if let Err(e) = ended {
        if e.is_panic() {
            error!(error = %e, "media task panicked");
        }
    }
}

impl SfuServer {
    pub async fn new(config: SfuConfig) -> Result<Arc<Self>, std::io::Error> {
        let shared_socket = Arc::new(UdpSocket::bind((config.udp_bind_ip, config.udp_port)).await?);
        let sock = socket2::SockRef::from(&*shared_socket);
        if let Some(size) = config.udp_recv_buffer_size {
            sock.set_recv_buffer_size(size)?;
        }
        if let Some(size) = config.udp_send_buffer_size {
            sock.set_send_buffer_size(size)?;
        }
        let host_ip = config.resolved_host_ip();
        if config.host_ip.is_none() && config.udp_bind_ip.is_unspecified() {
            warn!(
                %host_ip,
                "no host_ip configured: ICE host candidate is loopback, remote clients need public_ip or host_ip"
            );
        }
        let udp_local_addr = shared_socket.local_addr()?;

        let all_peers: Peers = Arc::new(RwLock::new(HashMap::new()));
        let routes: RouteTable = Arc::default();
        let counters: Arc<Counters> = Arc::default();

        // Spawn UDP reader.
        let reader = tokio::spawn(udp_reader(
            Arc::clone(&shared_socket),
            Arc::clone(&all_peers),
            Arc::clone(&routes),
            Arc::clone(&counters),
        ));
        let reader_abort = reader.abort_handle();
        let reader_stopped = watch::Sender::new(false);
        watch_reader(reader, reader_stopped.clone());

        Ok(Arc::new(Self {
            rooms: Arc::new(RwLock::new(HashMap::new())),
            all_peers,
            socket: shared_socket,
            routes,
            udp_local_addr,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            next_peer_gen: std::sync::atomic::AtomicU64::new(1),
            bwe_kbps: config.bwe_kbps,
            host_ip,
            public_ip: config.public_ip,
            allow_private_ice: config.allow_private_ice_candidates,
            reader_abort,
            reader_stopped,
            media_tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            taps: TapRegistry::default(),
            signaling: Arc::new(RwLock::new(SignalingState::new())),
            counters,
        }))
    }

    #[cfg_attr(not(feature = "recording"), allow(dead_code))]
    pub(crate) fn taps(&self) -> TapRegistry {
        Arc::clone(&self.taps)
    }

    pub(crate) fn counters(&self) -> &Counters {
        &self.counters
    }

    /// Resolves when the UDP reader ended without being asked to. Never
    /// resolves otherwise.
    pub(crate) async fn reader_stopped(&self) {
        let mut stopped = self.reader_stopped.subscribe();
        if stopped.wait_for(|stopped| *stopped).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn report_reader_stopped(&self) {
        self.reader_stopped.send_replace(true);
    }

    pub(crate) fn shutdown(&self) {
        self.reader_abort.abort();
        let mut tasks = self.media_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.abort_all();
    }

    fn media_guard(&self, pid: ParticipantId, gen: u64, room_peers: Peers) -> MediaTaskGuard {
        MediaTaskGuard(Some(MediaRelease {
            sessions: Arc::clone(&self.sessions),
            all_peers: Arc::clone(&self.all_peers),
            room_peers,
            routes: Arc::clone(&self.routes),
            pid,
            gen,
        }))
    }

    fn spawn_room_task<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.media_tasks.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(ended) = tasks.try_join_next() {
            log_task_panic(ended);
        }
        tasks.spawn(fut);
    }

    fn spawn_media<F>(&self, guard: MediaTaskGuard, fut: F)
    where
        F: std::future::Future<Output = MediaExit> + Send + 'static,
    {
        let mut tasks = self.media_tasks.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(ended) = tasks.try_join_next() {
            log_task_panic(ended);
        }
        tasks.spawn(async move {
            let mut guard = guard;
            let ws_tx = match fut.await {
                MediaExit::Closed(ws_tx) | MediaExit::PathLost(ws_tx) => ws_tx,
                MediaExit::Released => return,
            };
            // Released first, so the offer this error asks for starts a new task.
            guard.release().await;
            send_offer_error(&ws_tx, 503, MEDIA_SESSION_ENDED);
        });
    }

    pub fn signaling_state(&self) -> Arc<RwLock<SignalingState>> {
        Arc::clone(&self.signaling)
    }

    pub fn udp_local_addr(&self) -> SocketAddr {
        self.udp_local_addr
    }

    /// Returns the current room of a participant with its peers and audio tap,
    /// resolved under one rooms lock so a closing room cannot hand out a stale tap.
    async fn room_media_for(
        &self,
        pid: &ParticipantId,
    ) -> Option<(String, Peers, Arc<tap::RoomTap>, Arc<RoomSpeakers>)> {
        let sess = self.sessions.read().await;
        let room_id = sess.get(pid)?.current_room_id.as_ref()?.clone();
        drop(sess);

        let rooms = self.rooms.read().await;
        let room = rooms.get(&room_id)?;
        let peers = Arc::clone(&room.peers);
        let speakers = Arc::clone(&room.speakers);
        let tap = room_tap(&self.taps, &room_id);
        Some((room_id, peers, tap, speakers))
    }

    /// Returns the shared Peers map for a participant's current room.
    async fn room_peers_for(&self, pid: &ParticipantId) -> Option<Peers> {
        let sess = self.sessions.read().await;
        let room_id = sess.get(pid)?.current_room_id.as_ref()?.clone();
        drop(sess);

        let rooms = self.rooms.read().await;
        rooms.get(&room_id).map(|r| Arc::clone(&r.peers))
    }
}

impl Drop for SfuServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl SignalingHooks for SfuServer {
    async fn on_message(
        &self,
        sdp: &SdpMessage,
        _raw: &str,
        pid: ParticipantId,
        self_tx: &WsSink,
        state: &Arc<RwLock<SignalingState>>,
    ) -> bool {
        match sdp {
            SdpMessage::Answer { .. } | SdpMessage::Offer { to: Some(_), .. } => {
                warn!(participant = %pid, kind = sdp.kind(), "peer-to-peer signaling refused under the SFU");
                let err = SdpMessage::Error {
                    code: 400,
                    message: "peer-to-peer offer/answer is not supported by the SFU".into(),
                };
                if let Ok(json) = serde_json::to_string(&err) {
                    let _ = self_tx.send(json);
                }
                true
            }

            SdpMessage::Offer { sdp, .. } => {
                let sess = self.sessions.read().await;
                let has_media = sess.get(&pid).map(|s| s.has_media_task).unwrap_or(false);
                drop(sess);

                let Some((media_room_id, room_peers, tap, speakers)) =
                    self.room_media_for(&pid).await
                else {
                    send_offer_error(self_tx, 409, "offer before join");
                    return true;
                };

                let sdp = self.filter_offer_candidates(pid, sdp, !has_media).await;

                if has_media {
                    // Renegotiation path.
                    let p = room_peers.read().await;
                    let Some(peer) = p.get(&pid) else {
                        drop(p);
                        warn!(participant = %pid, "renegotiation without a live media task, starting fresh");
                        if let Some(s) = self.sessions.write().await.get_mut(&pid) {
                            s.has_media_task = false;
                        }
                        send_offer_error(self_tx, 503, MEDIA_SESSION_ENDED);
                        return true;
                    };
                    {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        let _ = peer
                            .cmd_tx
                            .send(PeerCmd::RenegotiationOffer { sdp, reply_tx });
                        drop(p);

                        match tokio::time::timeout(RENEGOTIATION_REPLY_TIMEOUT, reply_rx).await {
                            Ok(Ok(answer_sdp)) if !answer_sdp.is_empty() => {
                                let answer_msg = SdpMessage::Answer {
                                    from: pid,
                                    to: pid,
                                    room_id: "sfu".into(),
                                    sdp: answer_sdp,
                                };
                                if let Ok(json) = serde_json::to_string(&answer_msg) {
                                    let _ = self_tx.send(json);
                                }
                            }
                            Ok(Ok(_)) => {
                                warn!(participant = %pid, "renegotiation produced empty SDP");
                                send_offer_error(self_tx, 400, "renegotiation failed");
                            }
                            Err(_) => {
                                warn!(participant = %pid, "renegotiation reply timed out");
                                send_offer_error(self_tx, 504, "renegotiation timed out");
                            }
                            Ok(Err(_)) => {
                                warn!(participant = %pid, "renegotiation reply channel closed");
                                if let Some(s) = self.sessions.write().await.get_mut(&pid) {
                                    s.has_media_task = false;
                                }
                                send_offer_error(self_tx, 503, MEDIA_SESSION_ENDED);
                            }
                        }
                    }
                    return true;
                }

                // First offer — build Rtc with shared socket address.
                let local_addr: SocketAddr = (self.host_ip, self.udp_local_addr.port()).into();

                let bwe = self.config_bwe_kbps().map(Bitrate::kbps);

                let mut rtc = sfu_rtc_config(bwe).build();

                if let Ok(c) = Candidate::host(local_addr, Protocol::Udp) {
                    rtc.add_local_candidate(c);
                }

                if let Some(public_ip) = self.public_ip() {
                    let public_addr: SocketAddr = (public_ip, self.udp_local_addr.port()).into();
                    if let Ok(c) = Candidate::host(public_addr, Protocol::Udp) {
                        rtc.add_local_candidate(c);
                        info!(%public_addr, "added public IP candidate");
                    }
                }

                let sdp = patch_sdp_directions(&sdp);

                let offer = match SdpOffer::from_sdp_string(&sdp) {
                    Ok(o) => o,
                    Err(e) => {
                        warn!(error = ?clip(&e.to_string()), "bad SDP offer");
                        send_offer_error(self_tx, 400, "invalid SDP offer");
                        return true;
                    }
                };

                let answer = match rtc.sdp_api().accept_offer(offer) {
                    Ok(a) => a,
                    Err(e) => {
                        warn!(error = ?clip(&e.to_string()), "accept_offer failed");
                        send_offer_error(self_tx, 400, "offer not accepted");
                        return true;
                    }
                };

                let answer_sdp = answer.to_sdp_string();
                for line in answer_sdp.lines() {
                    if line.starts_with("m=")
                        || line.starts_with("a=sendrecv")
                        || line.starts_with("a=recvonly")
                        || line.starts_with("a=sendonly")
                        || line.starts_with("a=inactive")
                    {
                        info!(participant = %pid, "SDP answer direction: {line}");
                    }
                }

                let initial_mids = parse_mids_from_sdp(&answer_sdp);
                info!(participant = %pid, count = initial_mids.len(), "parsed mids from SDP answer");
                for (mid, kind) in &initial_mids {
                    info!(participant = %pid, ?mid, ?kind, "SDP mid");
                }

                // Drain pending Transmit events (DTLS handshake packets).
                loop {
                    match rtc.poll_output() {
                        Ok(Output::Transmit(t)) => {
                            media::send_datagram(
                                &self.socket,
                                &self.counters,
                                &t.contents,
                                t.destination,
                            );
                        }
                        Ok(Output::Event(_)) => {}
                        Ok(Output::Timeout(_)) => break,
                        Err(_) => break,
                    }
                }

                let (own_audio_pt, own_video_pt) = parse_pts_from_sdp(&answer_sdp);
                info!(participant = %pid, ?own_audio_pt, ?own_video_pt, "negotiated PTs");

                let answer_msg = SdpMessage::Answer {
                    from: pid,
                    to: pid,
                    room_id: "sfu".into(),
                    sdp: answer_sdp,
                };
                if let Ok(json) = serde_json::to_string(&answer_msg) {
                    let _ = self_tx.send(json);
                }

                info!(participant = %pid, %local_addr, "SDP negotiated");

                let peer_gen = self
                    .next_peer_gen
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                let audio_inflight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let video_inflight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let udp_inflight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let ice_ufrag =
                    media::UfragRegistration::new(&self.routes, &mut rtc, pid, peer_gen);
                let sfu_peer = SfuPeer {
                    cmd_tx,
                    ws_tx: self_tx.clone(),
                    gen: peer_gen,
                    audio_inflight: std::sync::Arc::clone(&audio_inflight),
                    video_inflight: std::sync::Arc::clone(&video_inflight),
                    udp_inflight: std::sync::Arc::clone(&udp_inflight),
                };
                {
                    let mut p = room_peers.write().await;
                    p.insert(
                        pid,
                        SfuPeer {
                            cmd_tx: sfu_peer.cmd_tx.clone(),
                            ws_tx: sfu_peer.ws_tx.clone(),
                            gen: peer_gen,
                            audio_inflight: std::sync::Arc::clone(&audio_inflight),
                            video_inflight: std::sync::Arc::clone(&video_inflight),
                            udp_inflight: std::sync::Arc::clone(&udp_inflight),
                        },
                    );
                }
                {
                    let mut ap = self.all_peers.write().await;
                    ap.insert(pid, sfu_peer);
                }

                {
                    let mut sess = self.sessions.write().await;
                    if let Some(s) = sess.get_mut(&pid) {
                        s.has_media_task = true;
                    }
                }

                let guard = self.media_guard(pid, peer_gen, Arc::clone(&room_peers));
                let peers_clone = Arc::clone(&room_peers);
                let socket_clone = Arc::clone(&self.socket);
                let routes_clone = Arc::clone(&self.routes);
                let ws_tx_clone = self_tx.clone();
                let counters = Arc::clone(&self.counters);
                self.spawn_media(guard, async move {
                    run_media(
                        rtc,
                        socket_clone,
                        local_addr,
                        pid,
                        cmd_rx,
                        audio_inflight,
                        video_inflight,
                        udp_inflight,
                        ice_ufrag,
                        peers_clone,
                        routes_clone,
                        own_audio_pt.unwrap_or(111),
                        own_video_pt.unwrap_or(96),
                        initial_mids,
                        ws_tx_clone,
                        media_room_id,
                        peer_gen,
                        tap,
                        MEDIA_PATH_TIMEOUT,
                        speakers,
                        counters,
                    )
                    .await
                });

                true
            }

            SdpMessage::IceCandidate { candidate, .. } => {
                self.forward_remote_candidate(pid, candidate).await;
                true
            }

            SdpMessage::RequestKeyframe { target, .. } => {
                // Honour the request only if both peers share a room: the
                // requester's current room must contain the target.
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(target) {
                        let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
                            from: KeyframeRequester::Client(pid),
                        });
                    }
                }
                true
            }

            SdpMessage::VideoSubscription { paused, .. } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(&pid) {
                        let _ = peer
                            .cmd_tx
                            .send(PeerCmd::SetPausedSources(paused.iter().copied().collect()));
                    }
                }
                true
            }

            SdpMessage::ScreenShareStarted {
                from,
                room_id,
                track_id,
            } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(from) {
                        let _ = peer.cmd_tx.send(PeerCmd::ScreenShareActive(true));
                    }
                    // WS broadcast screen_share_started for transceiver routing
                    let msg = SdpMessage::ScreenShareStarted {
                        from: *from,
                        room_id: room_id.clone(),
                        track_id: *track_id,
                    };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        for (id, peer) in p.iter() {
                            if *id != pid {
                                let _ = peer.ws_tx.send(json.clone());
                            }
                        }
                    }
                }
                // Update signaling media state + broadcast room_status
                {
                    let mut st = state.write().await;
                    if let Some(room) = st.room_mut(room_id) {
                        room.set_screen_sharing(&pid, true);
                    }
                    broadcast_room_status(&st, room_id);
                }
                true
            }

            SdpMessage::ScreenShareStopped {
                from,
                room_id,
                track_id,
            } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(from) {
                        let _ = peer.cmd_tx.send(PeerCmd::ScreenShareActive(false));
                    }
                    // WS broadcast screen_share_stopped for transceiver routing
                    let msg = SdpMessage::ScreenShareStopped {
                        from: *from,
                        room_id: room_id.clone(),
                        track_id: *track_id,
                    };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        for (id, peer) in p.iter() {
                            if *id != pid {
                                let _ = peer.ws_tx.send(json.clone());
                                let _ = peer
                                    .cmd_tx
                                    .send(PeerCmd::SourceScreenStopped { pid: *from });
                            }
                        }
                    }
                }
                // Update signaling media state + broadcast room_status
                {
                    let mut st = state.write().await;
                    if let Some(room) = st.room_mut(room_id) {
                        room.set_screen_sharing(&pid, false);
                    }
                    broadcast_room_status(&st, room_id);
                }
                true
            }

            SdpMessage::MuteAudio { from, room_id } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(from) {
                        let _ = peer.cmd_tx.send(PeerCmd::SetMuted(true));
                    }
                    for (id, peer) in p.iter() {
                        if *id != *from {
                            let _ = peer.cmd_tx.send(PeerCmd::PeerMuteChanged {
                                pid: *from,
                                muted: true,
                            });
                        }
                    }
                }
                // Update signaling media state + broadcast room_status
                {
                    let mut st = state.write().await;
                    if let Some(room) = st.room_mut(room_id) {
                        room.set_audio_muted(&pid, true);
                    }
                    broadcast_room_status(&st, room_id);
                }
                true
            }

            SdpMessage::UnmuteAudio { from, room_id } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    if let Some(peer) = p.get(from) {
                        let _ = peer.cmd_tx.send(PeerCmd::SetMuted(false));
                    }
                    for (id, peer) in p.iter() {
                        if *id != *from {
                            let _ = peer.cmd_tx.send(PeerCmd::PeerMuteChanged {
                                pid: *from,
                                muted: false,
                            });
                        }
                    }
                }
                // Update signaling media state + broadcast room_status
                {
                    let mut st = state.write().await;
                    if let Some(room) = st.room_mut(room_id) {
                        room.set_audio_muted(&pid, false);
                    }
                    broadcast_room_status(&st, room_id);
                }
                true
            }

            SdpMessage::MuteVideo { room_id, .. } => {
                // Update signaling media state + broadcast room_status
                let mut st = state.write().await;
                if let Some(room) = st.room_mut(room_id) {
                    room.set_video_muted(&pid, true);
                }
                broadcast_room_status(&st, room_id);
                true
            }

            SdpMessage::UnmuteVideo { room_id, .. } => {
                // Update signaling media state + broadcast room_status
                let mut st = state.write().await;
                if let Some(room) = st.room_mut(room_id) {
                    room.set_video_muted(&pid, false);
                }
                broadcast_room_status(&st, room_id);
                true
            }

            SdpMessage::VideoConfigChanged {
                from,
                room_id,
                width,
                height,
                fps,
            } => {
                if let Some(room_peers) = self.room_peers_for(&pid).await {
                    let p = room_peers.read().await;
                    let msg = SdpMessage::VideoConfigChanged {
                        from: *from,
                        room_id: room_id.clone(),
                        width: *width,
                        height: *height,
                        fps: *fps,
                    };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        for (id, peer) in p.iter() {
                            if *id != pid {
                                let _ = peer.ws_tx.send(json.clone());
                            }
                        }
                    }
                }
                true
            }

            SdpMessage::Join { room_id, .. } => {
                // Prune stale members from signaling state and notify
                // media tasks (PeerCmd::PeerLeft) BEFORE the default dispatch
                // creates the new peer. WS notification is handled by
                // room_status broadcast in dispatch.
                {
                    let mut st = state.write().await;
                    let pruned = st
                        .room_mut(room_id)
                        .map(|r| r.prune_stale())
                        .unwrap_or_default();
                    drop(st);

                    // Notify media tasks so stale source_slots are cleaned up
                    // and MIDs are correctly reassigned on reconnect.
                    if !pruned.is_empty() {
                        let rooms = self.rooms.read().await;
                        if let Some(room) = rooms.get(room_id) {
                            let p = room.peers.read().await;
                            for stale_pid in &pruned {
                                info!(participant = %stale_pid, room = room_id, "SFU: pruned stale member on join, sending PeerLeft to media tasks");
                                for (id, peer) in p.iter() {
                                    if id != stale_pid {
                                        let _ =
                                            peer.cmd_tx.send(PeerCmd::PeerLeft { pid: *stale_pid });
                                    }
                                }
                            }
                        }
                    }

                    // Rapid reconnect: if the joining participant is already in
                    // room_peers but was NOT caught by prune_stale, notify other
                    // media tasks so they clear the stale source_slot.  Without
                    // this, the old slot is silently reused and no keyframe is
                    // requested for the new media stream → frozen video.
                    if !pruned.contains(&pid) {
                        let rooms = self.rooms.read().await;
                        if let Some(room) = rooms.get(room_id) {
                            let p = room.peers.read().await;
                            if p.contains_key(&pid) {
                                info!(participant = %pid, room = room_id, "SFU: re-join detected (not pruned), sending PeerLeft to media tasks");
                                for (id, peer) in p.iter() {
                                    if *id != pid {
                                        let _ = peer.cmd_tx.send(PeerCmd::PeerLeft { pid });
                                    }
                                }
                            }
                        }
                    }
                }

                {
                    let mut sess = self.sessions.write().await;
                    sess.insert(
                        pid,
                        PeerSession {
                            has_media_task: false,
                            current_room_id: Some(room_id.clone()),
                            remote_candidates: HashSet::new(),
                        },
                    );
                }

                {
                    let mut r = self.rooms.write().await;
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        r.entry(room_id.clone())
                    {
                        let room = slot.insert(RoomState::new());
                        self.spawn_room_task(run_election(
                            room_id.clone(),
                            Arc::downgrade(&room.speakers),
                            Arc::downgrade(&room.peers),
                        ));
                    }
                }

                {
                    let rooms = self.rooms.read().await;
                    if let Some(room) = rooms.get(room_id) {
                        let p = room.peers.read().await;
                        let remote_count = p.len();
                        for peer in p.values() {
                            let _ = peer.cmd_tx.send(PeerCmd::PeerCountChanged {
                                remote_peer_count: remote_count,
                            });
                        }
                    }
                }

                false
            }

            _ => false,
        }
    }

    async fn on_disconnect(
        &self,
        pid: ParticipantId,
        affected_rooms: &[(String, bool)],
        state: &Arc<RwLock<SignalingState>>,
    ) {
        let session = {
            let mut sessions = self.sessions.write().await;
            if state.read().await.connection_gen(&pid).is_some() {
                return;
            }
            sessions.remove(&pid)
        };
        self.routes.remove_participant(pid);
        self.all_peers.write().await.remove(&pid);

        for (room_id, _) in affected_rooms {
            let room_peers = {
                let rooms = self.rooms.read().await;
                rooms.get(room_id).map(|r| Arc::clone(&r.peers))
            };
            if let Some(room_peers) = room_peers {
                let screen_stopped = SdpMessage::ScreenShareStopped {
                    from: pid,
                    room_id: room_id.clone(),
                    track_id: 0,
                };
                let mut p = room_peers.write().await;
                p.remove(&pid);
                if let Ok(json) = serde_json::to_string(&screen_stopped) {
                    for peer in p.values() {
                        let _ = peer.ws_tx.send(json.clone());
                        // Clear stale source slot so a reconnect gets fresh MIDs.
                        let _ = peer.cmd_tx.send(PeerCmd::PeerLeft { pid });
                    }
                }
                drop(p);
            }
            self.remove_room_if_unused(room_id, state).await;
        }

        if let Some(room_id) = session.and_then(|s| s.current_room_id) {
            self.remove_room_if_unused(&room_id, state).await;
        }
    }
}

impl SfuServer {
    async fn remove_room_if_unused(&self, room_id: &str, state: &RwLock<SignalingState>) {
        let mut rooms = self.rooms.write().await;
        if !rooms.contains_key(room_id) || state.read().await.room(room_id).is_some() {
            return;
        }
        let in_use = self
            .sessions
            .read()
            .await
            .values()
            .any(|s| s.current_room_id.as_deref() == Some(room_id));
        if !in_use {
            rooms.remove(room_id);
            self.taps.remove_if(room_id, |_, t| !t.is_active());
        }
    }
}

/// `Rtc` configuration for one participant. A single video codec (VP8) is
/// enabled: forwarded RTP is relabelled with the receiver's payload type,
/// which is only correct when sender and receiver use the same codec.
fn sfu_rtc_config(bwe: Option<Bitrate>) -> RtcConfig {
    let mut config = RtcConfig::new().set_rtp_mode(true).enable_bwe(bwe);
    let cc = config.codec_config();
    cc.enable_h264(false);
    cc.enable_vp9(false);
    config
}

fn send_offer_error(tx: &WsSink, code: u16, message: &str) {
    let err = SdpMessage::Error {
        code,
        message: message.to_owned(),
    };
    if let Ok(json) = serde_json::to_string(&err) {
        let _ = tx.send(json);
    }
}

const RENEGOTIATION_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MEDIA_PATH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const MEDIA_SESSION_ENDED: &str = "media session ended, send a new offer";

struct MediaRelease {
    sessions: Sessions,
    all_peers: Peers,
    room_peers: Peers,
    routes: RouteTable,
    pid: ParticipantId,
    gen: u64,
}

impl MediaRelease {
    async fn run(self) {
        {
            let mut p = self.room_peers.write().await;
            if p.get(&self.pid).is_some_and(|p| p.gen == self.gen) {
                p.remove(&self.pid);
            }
        }
        if release_media_session(&self.sessions, &self.all_peers, self.pid, self.gen).await {
            self.routes.remove_participant(self.pid);
        }
    }
}

struct MediaTaskGuard(Option<MediaRelease>);

impl MediaTaskGuard {
    async fn release(&mut self) {
        if let Some(release) = self.0.take() {
            release.run().await;
        }
    }
}

impl Drop for MediaTaskGuard {
    fn drop(&mut self) {
        let Some(release) = self.0.take() else {
            return;
        };
        if std::thread::panicking() {
            error!(participant = %release.pid, "media task panicked");
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(release.run());
        }
    }
}

/// Resets a participant's session after its media task ended, unless a newer
/// media task already replaced it, so the next offer starts a fresh one.
async fn release_media_session(
    sessions: &RwLock<HashMap<ParticipantId, PeerSession>>,
    all_peers: &RwLock<HashMap<ParticipantId, SfuPeer>>,
    pid: ParticipantId,
    gen: u64,
) -> bool {
    let mut ap = all_peers.write().await;
    if !ap.get(&pid).is_some_and(|p| p.gen == gen) {
        return false;
    }
    ap.remove(&pid);
    drop(ap);
    if let Some(s) = sessions.write().await.get_mut(&pid) {
        s.has_media_task = false;
    }
    true
}

// Private helpers for SfuServer config access.
impl SfuServer {
    async fn forward_remote_candidate(&self, pid: ParticipantId, candidate: &str) {
        let Ok(cand) = Candidate::from_sdp_string(candidate) else {
            return;
        };
        {
            let mut sess = self.sessions.write().await;
            let Some(s) = sess.get_mut(&pid) else {
                return;
            };
            match ice_filter::admit(
                cand.addr(),
                self.allow_private_ice,
                &mut s.remote_candidates,
            ) {
                ice_filter::Admission::Accepted => {}
                ice_filter::Admission::Refused => {
                    debug!(participant = %pid, addr = %cand.addr(), "ice candidate refused");
                    return;
                }
                ice_filter::Admission::CapReached => {
                    debug!(participant = %pid, "ice candidate cap reached");
                    return;
                }
            }
        }
        if let Some(peer) = self.all_peers.read().await.get(&pid) {
            let _ = peer.cmd_tx.send(PeerCmd::IceCandidate(cand));
        }
    }

    async fn filter_offer_candidates(&self, pid: ParticipantId, sdp: &str, fresh: bool) -> String {
        let mut sess = self.sessions.write().await;
        let mut scratch = HashSet::new();
        let seen = match sess.get_mut(&pid) {
            Some(s) => {
                if fresh {
                    s.remote_candidates.clear();
                }
                &mut s.remote_candidates
            }
            None => &mut scratch,
        };
        let (sdp, dropped) = ice_filter::filter_sdp_candidates(sdp, self.allow_private_ice, seen);
        if dropped > 0 {
            debug!(participant = %pid, dropped, "offer ice candidates refused");
        }
        sdp
    }

    fn config_bwe_kbps(&self) -> Option<u64> {
        self.bwe_kbps.map(|v| v as u64)
    }

    fn public_ip(&self) -> Option<std::net::IpAddr> {
        self.public_ip
    }
}

// ── Integration tests ─────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signaling::engine::{run_connection, SignalingState};
    use crate::signaling::transport::{ConnectionReader, IncomingConnection, OUTBOUND_QUEUE_CAP};
    use crate::signaling::SdpMessage;
    use std::future::Future;
    use std::pin::Pin;
    use tokio::sync::mpsc;

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(n))
    }

    /// Mock ConnectionReader backed by an mpsc channel.
    struct MockReader {
        rx: mpsc::UnboundedReceiver<String>,
    }

    impl ConnectionReader for MockReader {
        fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async { self.rx.recv().await })
        }
    }

    /// A test peer: send messages via `tx`, receive server responses via `out_rx`.
    struct TestPeer {
        tx: mpsc::UnboundedSender<String>,
        out_rx: mpsc::Receiver<String>,
        out_tx: WsSink,
    }

    impl TestPeer {
        fn send(&self, msg: &SdpMessage) {
            let json = serde_json::to_string(msg).unwrap();
            self.tx.send(json).unwrap();
        }

        async fn recv(&mut self) -> SdpMessage {
            let json = tokio::time::timeout(std::time::Duration::from_secs(2), self.out_rx.recv())
                .await
                .expect("timeout waiting for message")
                .expect("channel closed");
            serde_json::from_str(&json).unwrap()
        }

        async fn try_recv(&mut self) -> Option<SdpMessage> {
            match tokio::time::timeout(std::time::Duration::from_millis(100), self.out_rx.recv())
                .await
            {
                Ok(Some(json)) => serde_json::from_str(&json).ok(),
                _ => None,
            }
        }

        async fn drain(&mut self) -> Vec<SdpMessage> {
            let mut msgs = Vec::new();
            while let Some(msg) = self.try_recv().await {
                msgs.push(msg);
            }
            msgs
        }

        fn disconnect(self) {
            drop(self.tx);
        }
    }

    struct TestCtx {
        state: Arc<RwLock<SignalingState>>,
        hooks: Arc<SfuServer>,
    }

    impl TestCtx {
        async fn new() -> Self {
            let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let addr = socket.local_addr().unwrap();

            let hooks = Arc::new(SfuServer {
                rooms: Arc::new(RwLock::new(HashMap::new())),
                all_peers: Arc::new(RwLock::new(HashMap::new())),
                socket,
                routes: Arc::default(),
                udp_local_addr: addr,
                sessions: Arc::new(RwLock::new(HashMap::new())),
                next_peer_gen: std::sync::atomic::AtomicU64::new(1),
                bwe_kbps: None,
                host_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                public_ip: None,
                allow_private_ice: false,
                reader_abort: tokio::spawn(std::future::pending::<()>()).abort_handle(),
                reader_stopped: watch::Sender::new(false),
                media_tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
                taps: TapRegistry::default(),
                signaling: Arc::new(RwLock::new(SignalingState::new())),
                counters: Arc::default(),
            });

            Self {
                state: hooks.signaling_state(),
                hooks,
            }
        }

        fn connect_peer(&self) -> (TestPeer, tokio::task::JoinHandle<()>) {
            self.connect_peer_with(Arc::clone(&self.hooks), std::future::pending())
        }

        fn connect_peer_with<H, F>(
            &self,
            hooks: Arc<H>,
            stop: F,
        ) -> (TestPeer, tokio::task::JoinHandle<()>)
        where
            H: SignalingHooks,
            F: Future<Output = ()> + Send + 'static,
        {
            let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
            let (out_tx, out_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);

            let out_tx_clone = out_tx.clone();
            let conn = IncomingConnection {
                reader: Box::new(MockReader { rx: in_rx }),
                writer: out_tx,
                writer_handle: None,
                context: crate::signaling::transport::ConnectionContext::new(),
            };

            let state = Arc::clone(&self.state);
            let handle = tokio::spawn(run_connection(conn, state, hooks, stop));

            (
                TestPeer {
                    tx: in_tx,
                    out_rx,
                    out_tx: out_tx_clone,
                },
                handle,
            )
        }

        async fn register_sfu_peer(&self, peer: &TestPeer, id: ParticipantId, room_id: &str) {
            let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
            let sfu_peer = SfuPeer {
                cmd_tx,
                ws_tx: peer.out_tx.clone(),
                gen: 0,
                audio_inflight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                video_inflight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                udp_inflight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            };

            let rooms = self.hooks.rooms.read().await;
            if let Some(room) = rooms.get(room_id) {
                room.peers.write().await.insert(id, sfu_peer.clone());
            }
            drop(rooms);

            self.hooks.all_peers.write().await.insert(id, sfu_peer);

            let mut sess = self.hooks.sessions.write().await;
            if let Some(s) = sess.get_mut(&id) {
                s.has_media_task = true;
            }
        }
    }

    async fn join_and_register(
        ctx: &TestCtx,
        peer: &mut TestPeer,
        id: ParticipantId,
        room_id: &str,
    ) {
        peer.send(&SdpMessage::Join {
            participant: id,
            room_id: room_id.into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        peer.recv().await; // Ready
        ctx.register_sfu_peer(peer, id, room_id).await;
    }

    impl TestPeer {
        /// Receives the next message, skipping any `RoomStatus` messages.
        async fn recv_skip_status(&mut self) -> SdpMessage {
            loop {
                let msg = self.recv().await;
                if matches!(msg, SdpMessage::RoomStatus { .. }) {
                    continue;
                }
                return msg;
            }
        }
    }

    // ── Signaling tests ────────────────────────────────────────────

    #[tokio::test]
    async fn test_two_peers_join_room() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "room1".into(),
            display_name: Some("Alice".into()),
            token: None,
            protocol: None,
        });
        let ready = a.recv().await;
        assert!(matches!(
            ready,
            SdpMessage::Ready {
                initiator: true,
                ..
            }
        ));

        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "room1".into(),
            display_name: Some("Bob".into()),
            token: None,
            protocol: None,
        });
        let ready_b = b.recv().await;
        match &ready_b {
            SdpMessage::Ready {
                peers, initiator, ..
            } => {
                assert!(!initiator);
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0], pid(1));
            }
            _ => panic!("expected Ready, got {:?}", ready_b),
        }

        // A receives room_status with B (pid(2)) present
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = a.drain().await;
        let has_b = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants
                    .iter()
                    .any(|p| p.id == pid(2) && p.display_name.as_deref() == Some("Bob"))
            } else {
                false
            }
        });
        assert!(
            has_b,
            "A should receive RoomStatus with Bob, got: {:?}",
            msgs
        );
    }

    #[tokio::test]
    async fn test_third_peer_joins_sees_both() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await; // Ready
        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await; // Ready
                        // Drain A's RoomStatus from both joins
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        a.drain().await;

        c.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        let ready_c = c.recv().await;
        match &ready_c {
            SdpMessage::Ready { peers, .. } => {
                assert_eq!(peers.len(), 2);
                assert!(peers.contains(&pid(1)));
                assert!(peers.contains(&pid(2)));
            }
            _ => panic!("expected Ready, got {:?}", ready_c),
        }

        // A and B should receive room_status with C (pid(3)) present
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let a_msgs = a.drain().await;
        assert!(a_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        }));
        let b_msgs = b.drain().await;
        assert!(b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        }));
    }

    #[tokio::test]
    async fn test_peer_leave_notifies_others() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await;
        a.recv().await;

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let msgs = a.drain().await;
        // B's departure is notified via room_status (no longer PeerLeft)
        let has_b_gone = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        });
        assert!(has_b_gone, "expected RoomStatus without B, got: {:?}", msgs);
    }

    #[tokio::test]
    async fn test_mute_broadcast() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r").await;
        a.recv().await;
        b.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        let has_mute = b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        });
        assert!(
            has_mute,
            "B should receive RoomStatus with audio_muted for pid(1), got: {:?}",
            b_msgs
        );

        let c_msgs = c.drain().await;
        let has_mute = c_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        });
        assert!(
            has_mute,
            "C should receive RoomStatus with audio_muted for pid(1), got: {:?}",
            c_msgs
        );
    }

    #[tokio::test]
    async fn test_unmute_broadcast() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        b.drain().await;

        a.send(&SdpMessage::UnmuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        let has_unmute = b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants
                    .iter()
                    .any(|p| p.id == pid(1) && !p.audio_muted)
            } else {
                false
            }
        });
        assert!(
            has_unmute,
            "B should receive RoomStatus with audio unmuted for pid(1), got: {:?}",
            b_msgs
        );
    }

    #[tokio::test]
    async fn test_screen_share_broadcast() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        let has_screen = b_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStarted { from, .. } if *from == pid(1)));
        assert!(
            has_screen,
            "B should receive ScreenShareStarted, got: {:?}",
            b_msgs
        );
    }

    #[tokio::test]
    async fn test_screen_share_stop_broadcast() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        b.drain().await;

        a.send(&SdpMessage::ScreenShareStopped {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        let has_stop = b_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStopped { from, .. } if *from == pid(1)));
        assert!(
            has_stop,
            "B should receive ScreenShareStopped, got: {:?}",
            b_msgs
        );
    }

    #[tokio::test]
    async fn test_disconnect_broadcasts_screen_share_stopped() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        b.drain().await;

        a.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let b_msgs = b.drain().await;
        let has_screen_stop = b_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStopped { from, .. } if *from == pid(1)));
        let has_a_gone = b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(1))
            } else {
                false
            }
        });
        assert!(
            has_screen_stop,
            "B should receive ScreenShareStopped on disconnect, got: {:?}",
            b_msgs
        );
        assert!(
            has_a_gone,
            "B should receive RoomStatus without A on disconnect, got: {:?}",
            b_msgs
        );
    }

    #[tokio::test]
    async fn test_video_config_broadcast() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r").await;
        a.recv().await;
        b.recv().await;

        a.send(&SdpMessage::VideoConfigChanged {
            from: pid(1),
            room_id: "r".into(),
            width: 1920,
            height: 1080,
            fps: 30,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        let has_config = b_msgs.iter().any(|m| {
            matches!(m,
            SdpMessage::VideoConfigChanged { from, width, height, fps, .. }
            if *from == pid(1) && *width == 1920 && *height == 1080 && *fps == 30)
        });
        assert!(
            has_config,
            "B should receive VideoConfigChanged, got: {:?}",
            b_msgs
        );

        let c_msgs = c.drain().await;
        let has_config = c_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::VideoConfigChanged { from, .. } if *from == pid(1)));
        assert!(
            has_config,
            "C should receive VideoConfigChanged, got: {:?}",
            c_msgs
        );
    }

    #[tokio::test]
    async fn test_mute_unmute_cycle() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = b.drain().await;
        assert!(msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        }));

        a.send(&SdpMessage::UnmuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = b.drain().await;
        assert!(msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants
                    .iter()
                    .any(|p| p.id == pid(1) && !p.audio_muted)
            } else {
                false
            }
        }));

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = b.drain().await;
        assert!(msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        }));
    }

    #[tokio::test]
    async fn test_disconnect_cleanup_state() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await;
        a.recv().await;

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let sess = ctx.hooks.sessions.read().await;
        assert!(
            !sess.contains_key(&pid(2)),
            "B's session should be cleaned up"
        );
        drop(sess);

        let rooms = ctx.hooks.rooms.read().await;
        assert!(rooms.contains_key("r"), "room should still exist");
    }

    #[tokio::test]
    async fn test_second_join_on_connection_changes_nothing() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r1".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        a.send(&SdpMessage::Join {
            participant: pid(9),
            room_id: "r2".into(),
            display_name: None,
            token: None,
            protocol: None,
        });

        let code = loop {
            if let SdpMessage::Error { code, .. } = a.recv_skip_status().await {
                break code;
            }
        };
        assert_eq!(code, 409);

        let sess = ctx.hooks.sessions.read().await;
        assert_eq!(
            sess.get(&pid(1)).and_then(|s| s.current_room_id.as_deref()),
            Some("r1")
        );
        assert!(!sess.contains_key(&pid(9)));
        drop(sess);
        assert!(!ctx.hooks.rooms.read().await.contains_key("r2"));
        assert!(ctx.state.read().await.room("r2").is_none());
    }

    async fn join_plain(peer: &mut TestPeer, id: ParticipantId, room_id: &str) {
        peer.send(&SdpMessage::Join {
            participant: id,
            room_id: room_id.into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        peer.recv().await;
    }

    async fn member_state(ctx: &TestCtx, room_id: &str, id: ParticipantId) -> Option<(bool, bool)> {
        let st = ctx.state.read().await;
        st.room(room_id)
            .and_then(|r| r.get(&id))
            .map(|m| (m.media_state.audio_muted, m.media_state.screen_sharing))
    }

    #[tokio::test]
    async fn test_messages_speaking_for_another_participant_are_dropped() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        join_plain(&mut b, pid(2), "r").await;

        a.send(&SdpMessage::Leave {
            participant: pid(2),
            room_id: "r".into(),
        });
        a.send(&SdpMessage::MuteAudio {
            from: pid(2),
            room_id: "r".into(),
        });
        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(2),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert_eq!(member_state(&ctx, "r", pid(2)).await, Some((false, false)));
    }

    #[tokio::test]
    async fn test_chat_message_is_rebuilt_from_the_connection() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        for (peer, id, name) in [(&mut a, pid(1), "Alice"), (&mut b, pid(2), "Bob")] {
            peer.send(&SdpMessage::Join {
                participant: id,
                room_id: "r".into(),
                display_name: Some(name.into()),
                token: None,
                protocol: None,
            });
            peer.recv().await;
        }
        b.drain().await;

        let raw = serde_json::json!({
            "type": "chat_message",
            "from": pid(1),
            "room_id": "r",
            "display_name": "Bob",
            "content": "hi",
            "timestamp": 7,
            "padding": "x".repeat(32 * 1024),
        });
        a.tx.send(raw.to_string()).unwrap();

        let received = b.recv_skip_status().await;
        let SdpMessage::ChatMessage {
            from,
            display_name,
            content,
            timestamp,
            ..
        } = received
        else {
            panic!("expected chat_message, got {received:?}");
        };
        assert_eq!(from, pid(1));
        assert_eq!(display_name.as_deref(), Some("Alice"));
        assert_eq!(content, "hi");
        assert_eq!(timestamp, 7);

        let st = ctx.state.read().await;
        let history = st.room("r").unwrap().chat_history();
        assert_eq!(history.len(), 1);
        let stored: serde_json::Value = serde_json::from_str(&history[0]).unwrap();
        assert!(stored.get("padding").is_none());
        assert_eq!(stored["display_name"], "Alice");
        assert!(history[0].len() < 1024);
    }

    #[tokio::test]
    async fn test_messages_for_another_room_are_dropped() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        join_plain(&mut c, pid(3), "other").await;
        c.drain().await;

        a.send(&SdpMessage::ChatMessage {
            from: pid(1),
            room_id: "other".into(),
            display_name: None,
            content: "hi".into(),
            timestamp: 0,
            encrypted: false,
            key_id: None,
        });
        a.send(&SdpMessage::E2eePublicKey {
            from: pid(1),
            room_id: "other".into(),
            public_key: "k".into(),
            identity_key: None,
            signature: None,
        });
        a.send(&SdpMessage::E2eeSenderKey {
            from: pid(1),
            to: pid(3),
            room_id: "r".into(),
            encrypted_key: "k".into(),
            key_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(c.drain().await.is_empty());
        let st = ctx.state.read().await;
        assert!(st.room("other").unwrap().chat_history().is_empty());
    }

    #[tokio::test]
    async fn test_client_answer_is_refused_by_sfu() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        join_plain(&mut b, pid(2), "r").await;
        b.drain().await;

        a.send(&SdpMessage::Answer {
            from: pid(1),
            to: pid(2),
            room_id: "r".into(),
            sdp: "v=0".into(),
        });

        let code = loop {
            if let SdpMessage::Error { code, .. } = a.recv_skip_status().await {
                break code;
            }
        };
        assert_eq!(code, 400);
        assert!(b.drain().await.is_empty());
    }

    #[tokio::test]
    async fn test_explicit_leave_runs_disconnect_cleanup() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        b.drain().await;

        a.send(&SdpMessage::Leave {
            participant: pid(1),
            room_id: "r".into(),
        });

        let remaining = loop {
            if let SdpMessage::RoomStatus { participants, .. } = b.recv().await {
                break participants;
            }
        };
        assert_eq!(
            remaining.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![pid(2)]
        );

        let rooms = ctx.hooks.rooms.read().await;
        let peers = rooms.get("r").expect("room kept for B").peers.read().await;
        assert!(!peers.contains_key(&pid(1)));
        drop(peers);
        drop(rooms);
        assert!(!ctx.hooks.all_peers.read().await.contains_key(&pid(1)));
        assert!(!ctx.hooks.sessions.read().await.contains_key(&pid(1)));
    }

    #[tokio::test]
    async fn test_last_participant_leave_removes_room() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;

        a.send(&SdpMessage::Leave {
            participant: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(!ctx.hooks.rooms.read().await.contains_key("r"));
        assert!(ctx.state.read().await.room("r").is_none());
    }

    #[tokio::test]
    async fn late_disconnect_of_a_refreshed_peer_keeps_its_new_session() {
        let ctx = TestCtx::new().await;
        let (mut old, _ho) = ctx.connect_peer();
        join_and_register(&ctx, &mut old, pid(1), "r").await;
        let affected = ctx.state.write().await.disconnect(&pid(1));
        assert_eq!(affected, vec![("r".to_owned(), true)]);

        let (mut new, _hn) = ctx.connect_peer();
        new.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        assert!(matches!(
            new.recv_skip_status().await,
            SdpMessage::Ready { .. }
        ));

        ctx.hooks.on_disconnect(pid(1), &affected, &ctx.state).await;
        assert!(ctx.hooks.room_media_for(&pid(1)).await.is_some());
    }

    #[tokio::test]
    async fn late_disconnect_keeps_a_room_rejoined_under_a_new_id() {
        let ctx = TestCtx::new().await;
        let (mut old, _ho) = ctx.connect_peer();
        join_and_register(&ctx, &mut old, pid(1), "r").await;
        let affected = ctx.state.write().await.disconnect(&pid(1));

        let (mut new, _hn) = ctx.connect_peer();
        new.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        assert!(matches!(
            new.recv_skip_status().await,
            SdpMessage::Ready { .. }
        ));

        ctx.hooks.on_disconnect(pid(1), &affected, &ctx.state).await;
        assert!(ctx.hooks.room_media_for(&pid(2)).await.is_some());
    }

    async fn next_error_code(peer: &mut TestPeer) -> u16 {
        loop {
            if let SdpMessage::Error { code, .. } = peer.recv_skip_status().await {
                return code;
            }
        }
    }

    #[tokio::test]
    async fn test_invalid_offer_gets_an_error() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;

        a.send(&SdpMessage::Offer {
            from: pid(1),
            to: None,
            room_id: "r".into(),
            sdp: "not sdp".into(),
        });

        assert_eq!(next_error_code(&mut a).await, 400);
    }

    #[tokio::test]
    async fn test_offer_after_media_task_died_gets_an_error_and_resets_session() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        if let Some(s) = ctx.hooks.sessions.write().await.get_mut(&pid(1)) {
            s.has_media_task = true;
        }

        a.send(&SdpMessage::Offer {
            from: pid(1),
            to: None,
            room_id: "r".into(),
            sdp: "v=0".into(),
        });

        assert_eq!(next_error_code(&mut a).await, 503);
        let sess = ctx.hooks.sessions.read().await;
        assert!(!sess.get(&pid(1)).unwrap().has_media_task);
    }

    #[tokio::test]
    async fn test_closed_renegotiation_reply_gets_503_and_resets_session() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;

        a.send(&SdpMessage::Offer {
            from: pid(1),
            to: None,
            room_id: "r".into(),
            sdp: "v=0".into(),
        });

        assert_eq!(next_error_code(&mut a).await, 503);
        let sess = ctx.hooks.sessions.read().await;
        assert!(!sess.get(&pid(1)).unwrap().has_media_task);
    }

    #[tokio::test]
    async fn test_stalled_renegotiation_reply_times_out_with_an_error() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (_, peers, _, _) = ctx.hooks.room_media_for(&pid(1)).await.unwrap();
        peers.write().await.get_mut(&pid(1)).unwrap().cmd_tx = cmd_tx;
        let held = tokio::spawn(async move {
            let mut replies = Vec::new();
            while let Some(cmd) = cmd_rx.recv().await {
                if let PeerCmd::RenegotiationOffer { reply_tx, .. } = cmd {
                    replies.push(reply_tx);
                }
            }
            replies
        });
        a.drain().await;

        tokio::time::pause();
        a.send(&SdpMessage::Offer {
            from: pid(1),
            to: None,
            room_id: "r".into(),
            sdp: "v=0".into(),
        });

        let code = loop {
            let json = a.out_rx.recv().await.unwrap();
            if let Ok(SdpMessage::Error { code, .. }) = serde_json::from_str(&json) {
                break code;
            }
        };
        assert_eq!(code, 504);
        held.abort();
    }

    #[tokio::test]
    async fn test_panicking_media_task_releases_session_peers_and_routes() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        let (_, room_peers, _, _) = ctx.hooks.room_media_for(&pid(1)).await.unwrap();
        let route: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        ctx.hooks.routes.insert(route, pid(1));

        let guard = ctx.hooks.media_guard(pid(1), 0, Arc::clone(&room_peers));
        ctx.hooks.spawn_media(guard, async { panic!("media") });

        let released = async {
            loop {
                let session_free = !ctx
                    .hooks
                    .sessions
                    .read()
                    .await
                    .get(&pid(1))
                    .unwrap()
                    .has_media_task;
                if session_free
                    && !ctx.hooks.all_peers.read().await.contains_key(&pid(1))
                    && !room_peers.read().await.contains_key(&pid(1))
                    && !ctx.hooks.routes.contains(&route)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), released)
            .await
            .expect("not released");
    }

    #[tokio::test]
    async fn test_lost_media_path_releases_the_session_before_the_error() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        let (_, room_peers, _, _) = ctx.hooks.room_media_for(&pid(1)).await.unwrap();
        let (ws_tx, mut ws_rx) = WsSink::channel(8);

        let guard = ctx.hooks.media_guard(pid(1), 0, Arc::clone(&room_peers));
        ctx.hooks
            .spawn_media(guard, async move { MediaExit::PathLost(ws_tx) });

        let json = tokio::time::timeout(std::time::Duration::from_secs(2), ws_rx.recv())
            .await
            .expect("no error sent")
            .unwrap();
        assert!(matches!(
            serde_json::from_str(&json),
            Ok(SdpMessage::Error { code: 503, .. })
        ));
        assert!(
            !ctx.hooks
                .sessions
                .read()
                .await
                .get(&pid(1))
                .unwrap()
                .has_media_task
        );
        assert!(!ctx.hooks.all_peers.read().await.contains_key(&pid(1)));
        assert!(!room_peers.read().await.contains_key(&pid(1)));
    }

    #[tokio::test]
    async fn test_closed_media_session_releases_the_session_before_the_error() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        let (_, room_peers, _, _) = ctx.hooks.room_media_for(&pid(1)).await.unwrap();
        let (ws_tx, mut ws_rx) = WsSink::channel(8);

        let guard = ctx.hooks.media_guard(pid(1), 0, Arc::clone(&room_peers));
        ctx.hooks
            .spawn_media(guard, async move { MediaExit::Closed(ws_tx) });

        let json = tokio::time::timeout(std::time::Duration::from_secs(2), ws_rx.recv())
            .await
            .expect("no error sent")
            .unwrap();
        match serde_json::from_str(&json) {
            Ok(SdpMessage::Error { code, message }) => {
                assert_eq!((code, message.as_str()), (503, MEDIA_SESSION_ENDED));
            }
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(
            !ctx.hooks
                .sessions
                .read()
                .await
                .get(&pid(1))
                .unwrap()
                .has_media_task
        );
        assert!(!ctx.hooks.all_peers.read().await.contains_key(&pid(1)));
        assert!(!room_peers.read().await.contains_key(&pid(1)));
    }

    fn browser_offer() -> String {
        use str0m::media::{Direction, MediaKind};
        let mut browser = RtcConfig::new().build();
        let mut changes = browser.sdp_api();
        changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
        let (offer, _pending) = changes.apply().unwrap();
        offer.to_sdp_string()
    }

    /// Negotiates a first offer, so a real media task runs for `id`.
    async fn start_media(peer: &mut TestPeer, id: ParticipantId, room_id: &str) {
        peer.send(&SdpMessage::Offer {
            from: id,
            to: None,
            room_id: room_id.into(),
            sdp: browser_offer(),
        });
        while !matches!(peer.recv().await, SdpMessage::Answer { .. }) {}
    }

    /// Each media task holds one clone of the counters until it ends.
    async fn media_tasks_left(ctx: &TestCtx, expected: usize) {
        let ended = async {
            while Arc::strong_count(&ctx.hooks.counters) != 1 + expected {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), ended)
            .await
            .expect("unexpected number of media tasks");
    }

    fn session_ended_errors(msgs: &[SdpMessage]) -> usize {
        msgs.iter()
            .filter(|m| matches!(m, SdpMessage::Error { message, .. } if message == MEDIA_SESSION_ENDED))
            .count()
    }

    fn error_codes(msgs: &[SdpMessage]) -> Vec<u16> {
        msgs.iter()
            .filter_map(|m| match m {
                SdpMessage::Error { code, .. } => Some(*code),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn test_leave_does_not_report_a_media_session_end() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        start_media(&mut a, pid(1), "r").await;
        media_tasks_left(&ctx, 1).await;

        a.send(&SdpMessage::Leave {
            participant: pid(1),
            room_id: "r".into(),
        });
        media_tasks_left(&ctx, 0).await;

        assert!(!a.out_tx.is_closed());
        assert_eq!(error_codes(&a.drain().await), Vec::<u16>::new());
    }

    #[tokio::test]
    async fn test_kick_does_not_report_a_media_session_end() {
        use crate::signaling::engine::Eviction;
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        start_media(&mut a, pid(1), "r").await;

        assert!(ctx
            .state
            .write()
            .await
            .evict(&pid(1), "r", Eviction::Kicked));
        media_tasks_left(&ctx, 0).await;

        assert!(!a.out_tx.is_closed());
        assert_eq!(error_codes(&a.drain().await), vec![403]);
    }

    #[tokio::test]
    async fn test_shutdown_does_not_report_a_media_session_end() {
        let ctx = TestCtx::new().await;
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (mut a, _ha) = ctx.connect_peer_with(Arc::clone(&ctx.hooks), async {
            let _ = stop_rx.await;
        });
        let (mut b, _hb) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        start_media(&mut a, pid(1), "r").await;
        join_plain(&mut b, pid(2), "r").await;
        start_media(&mut b, pid(2), "r").await;
        media_tasks_left(&ctx, 2).await;

        stop_tx.send(()).unwrap();
        media_tasks_left(&ctx, 1).await;
        let a_msgs = a.drain().await;
        assert_eq!(error_codes(&a_msgs), vec![503]);
        assert_eq!(session_ended_errors(&a_msgs), 0);

        ctx.hooks.shutdown();
        media_tasks_left(&ctx, 0).await;
        assert!(!b.out_tx.is_closed());
        assert_eq!(error_codes(&b.drain().await), Vec::<u16>::new());
    }

    #[tokio::test]
    async fn test_ufrag_index_follows_media_sessions() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        join_plain(&mut a, pid(1), "r").await;
        assert_eq!(ctx.hooks.routes.ufrag_count(), 0);
        start_media(&mut a, pid(1), "r").await;
        join_plain(&mut b, pid(2), "r").await;
        start_media(&mut b, pid(2), "r").await;
        assert_eq!(ctx.hooks.routes.ufrag_count(), 2);

        a.send(&SdpMessage::Leave {
            participant: pid(1),
            room_id: "r".into(),
        });
        media_tasks_left(&ctx, 1).await;
        assert_eq!(ctx.hooks.routes.ufrag_count(), 1);

        ctx.hooks.shutdown();
        media_tasks_left(&ctx, 0).await;
        assert_eq!(ctx.hooks.routes.ufrag_count(), 0);
    }

    /// A client with its own `Rtc`, able to add transceivers and offer again
    /// when the SFU sends `request_renegotiation`.
    struct MediaClient {
        rtc: str0m::Rtc,
        pending: Option<str0m::change::SdpPendingOffer>,
    }

    impl MediaClient {
        fn new() -> Self {
            Self {
                rtc: RtcConfig::new().build(),
                pending: None,
            }
        }

        /// Offers `pairs` more audio and video transceivers.
        fn offer(&mut self, pairs: u32) -> String {
            use str0m::media::{Direction, MediaKind};
            let mut changes = self.rtc.sdp_api();
            for _ in 0..pairs {
                changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
                changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
            }
            let (offer, pending) = changes.apply().unwrap();
            self.pending = Some(pending);
            offer.to_sdp_string()
        }

        fn accept(&mut self, answer: &str) {
            let answer = str0m::change::SdpAnswer::from_sdp_string(answer).unwrap();
            let pending = self.pending.take().expect("answer without an offer");
            self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
        }
    }

    fn send_offer(peer: &TestPeer, id: ParticipantId, room_id: &str, sdp: String) {
        peer.send(&SdpMessage::Offer {
            from: id,
            to: None,
            room_id: room_id.into(),
            sdp,
        });
    }

    /// Queues one video packet from `from` at `to`'s media task, as the
    /// fan-out of `from`'s task does.
    async fn forward_video(ctx: &TestCtx, from: ParticipantId, to: ParticipantId, seq_no: u64) {
        let peers = ctx.hooks.all_peers.read().await;
        let peer = peers.get(&to).expect("receiver has a media task");
        peer.video_inflight
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let media = ForwardedMedia {
            seq_no,
            time: 90_000,
            marker: true,
            payload: vec![0u8; 100].into(),
            is_audio: false,
            is_screen: false,
            source_pid: from,
            wallclock: std::time::Instant::now(),
            ext_vals: Arc::default(),
        };
        assert!(peer.cmd_tx.send(PeerCmd::Media(media)).is_ok());
    }

    /// Plays the client of `id`: answers every `request_renegotiation` with
    /// an offer, until the sources in `expected` are all routed. Returns the
    /// slots that were requested.
    async fn renegotiate_until_routed(
        peer: &mut TestPeer,
        client: &mut MediaClient,
        id: ParticipantId,
        expected: &[ParticipantId],
    ) -> Vec<u32> {
        let mut requested = Vec::new();
        let mut routed = HashSet::new();
        let pump = async {
            while !expected.iter().all(|source| routed.contains(source)) {
                let json = peer.out_rx.recv().await.expect("connection closed");
                match serde_json::from_str(&json).unwrap() {
                    SdpMessage::RequestRenegotiation { needed_slots, .. } => {
                        requested.push(needed_slots);
                        send_offer(peer, id, "r", client.offer(needed_slots));
                    }
                    SdpMessage::Answer { sdp, .. } => client.accept(&sdp),
                    SdpMessage::SourceRouted { from, .. } => {
                        routed.insert(from);
                    }
                    _ => {}
                }
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(5), pump)
            .await
            .is_err()
        {
            panic!("routed {routed:?} after requests {requested:?}, expected {expected:?}");
        }
        requested
    }

    #[tokio::test]
    async fn test_joins_close_together_both_get_a_slot_at_a_full_receiver() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();
        let (mut d, _hd) = ctx.connect_peer();

        // A pre-allocates one slot and B takes it: the room uses every slot.
        let mut client = MediaClient::new();
        join_plain(&mut a, pid(1), "r").await;
        send_offer(&a, pid(1), "r", client.offer(2));
        join_plain(&mut b, pid(2), "r").await;
        start_media(&mut b, pid(2), "r").await;
        forward_video(&ctx, pid(2), pid(1), 1).await;
        let requested = renegotiate_until_routed(&mut a, &mut client, pid(1), &[pid(2)]).await;
        assert_eq!(requested, Vec::<u32>::new());

        // C and D join before either sends its offer. Both joins report the
        // same peer count, so A is asked for C's slot only, and has
        // negotiated it by the time D joins.
        join_plain(&mut c, pid(3), "r").await;
        let asked_at_join = loop {
            let json = a.out_rx.recv().await.unwrap();
            match serde_json::from_str(&json).unwrap() {
                SdpMessage::RequestRenegotiation { needed_slots, .. } => break needed_slots,
                SdpMessage::Answer { sdp, .. } => client.accept(&sdp),
                _ => {}
            }
        };
        assert_eq!(asked_at_join, 1);
        send_offer(&a, pid(1), "r", client.offer(asked_at_join));
        loop {
            if let SdpMessage::Answer { sdp, .. } = a.recv().await {
                client.accept(&sdp);
                break;
            }
        }
        join_plain(&mut d, pid(4), "r").await;
        start_media(&mut c, pid(3), "r").await;
        start_media(&mut d, pid(4), "r").await;

        // Both send media. D finds no slot at A: many packets, one request.
        forward_video(&ctx, pid(3), pid(1), 1).await;
        for seq_no in 1..=200 {
            forward_video(&ctx, pid(4), pid(1), seq_no).await;
        }
        let requested =
            renegotiate_until_routed(&mut a, &mut client, pid(1), &[pid(3), pid(4)]).await;
        assert_eq!(requested, vec![1]);
    }

    /// The SFU hooks behind a policy that proves the claimed identity, so a
    /// second connection supersedes the first one.
    struct Identified(Arc<SfuServer>);

    impl SignalingHooks for Identified {
        async fn on_message(
            &self,
            sdp: &SdpMessage,
            raw: &str,
            pid: ParticipantId,
            self_tx: &WsSink,
            state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            self.0.on_message(sdp, raw, pid, self_tx, state).await
        }

        async fn on_disconnect(
            &self,
            pid: ParticipantId,
            affected_rooms: &[(String, bool)],
            state: &Arc<RwLock<SignalingState>>,
        ) {
            self.0.on_disconnect(pid, affected_rooms, state).await
        }

        async fn on_authenticate(
            &self,
            claimed: ParticipantId,
            _room_id: &str,
            _token: Option<&str>,
            _context: &crate::signaling::transport::ConnectionContext,
        ) -> Result<crate::domain::Admission, String> {
            Ok(crate::domain::Admission::identified(claimed))
        }
    }

    #[tokio::test]
    async fn test_superseded_connection_does_not_report_a_media_session_end() {
        let ctx = TestCtx::new().await;
        let hooks = Arc::new(Identified(Arc::clone(&ctx.hooks)));
        let (mut old, _ho) = ctx.connect_peer_with(Arc::clone(&hooks), std::future::pending());
        join_plain(&mut old, pid(1), "r").await;
        start_media(&mut old, pid(1), "r").await;
        media_tasks_left(&ctx, 1).await;

        let (mut new, _hn) = ctx.connect_peer_with(hooks, std::future::pending());
        join_plain(&mut new, pid(1), "r").await;
        // The first task stays until the new offer replaces its peer.
        media_tasks_left(&ctx, 1).await;
        start_media(&mut new, pid(1), "r").await;
        media_tasks_left(&ctx, 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let old_msgs = old.drain().await;
        assert_eq!(error_codes(&old_msgs), vec![409]);
        assert_eq!(error_codes(&new.drain().await), Vec::<u16>::new());
        assert!(
            ctx.hooks
                .sessions
                .read()
                .await
                .get(&pid(1))
                .unwrap()
                .has_media_task
        );
        assert!(ctx.hooks.all_peers.read().await.contains_key(&pid(1)));
        assert_eq!(ctx.hooks.routes.ufrag_count(), 1);
    }

    #[tokio::test]
    async fn test_release_media_session_keeps_a_newer_task() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        ctx.hooks
            .all_peers
            .write()
            .await
            .get_mut(&pid(1))
            .unwrap()
            .gen = 2;

        release_media_session(&ctx.hooks.sessions, &ctx.hooks.all_peers, pid(1), 1).await;
        assert!(
            ctx.hooks
                .sessions
                .read()
                .await
                .get(&pid(1))
                .unwrap()
                .has_media_task
        );

        release_media_session(&ctx.hooks.sessions, &ctx.hooks.all_peers, pid(1), 2).await;
        assert!(
            !ctx.hooks
                .sessions
                .read()
                .await
                .get(&pid(1))
                .unwrap()
                .has_media_task
        );
        assert!(!ctx.hooks.all_peers.read().await.contains_key(&pid(1)));
    }

    #[test]
    fn test_host_ip_comes_from_config() {
        let mut config = SfuConfig::default();
        assert_eq!(
            config.resolved_host_ip(),
            std::net::IpAddr::from([127, 0, 0, 1])
        );
        config.udp_bind_ip = std::net::IpAddr::from([10, 0, 0, 5]);
        assert_eq!(
            config.resolved_host_ip(),
            std::net::IpAddr::from([10, 0, 0, 5])
        );
        config.host_ip = Some(std::net::IpAddr::from([192, 168, 1, 2]));
        assert_eq!(
            config.resolved_host_ip(),
            std::net::IpAddr::from([192, 168, 1, 2])
        );
    }

    #[tokio::test]
    async fn test_udp_buffer_sizes_are_applied() {
        let config = SfuConfig {
            udp_port: 0,
            udp_bind_ip: std::net::IpAddr::from([127, 0, 0, 1]),
            udp_recv_buffer_size: Some(4096),
            udp_send_buffer_size: Some(4096),
            ..Default::default()
        };
        let sfu = SfuServer::new(config).await.unwrap();
        let sock = socket2::SockRef::from(&*sfu.socket);
        assert!((4096..=8192).contains(&sock.recv_buffer_size().unwrap()));
        assert!((4096..=8192).contains(&sock.send_buffer_size().unwrap()));
    }

    #[tokio::test]
    async fn test_public_ip_is_advertised_without_env() {
        let config = SfuConfig {
            udp_port: 0,
            udp_bind_ip: std::net::IpAddr::from([127, 0, 0, 1]),
            public_ip: Some(std::net::IpAddr::from([203, 0, 113, 7])),
            ..Default::default()
        };
        let sfu = SfuServer::new(config).await.unwrap();
        assert_eq!(
            sfu.public_ip(),
            Some(std::net::IpAddr::from([203, 0, 113, 7]))
        );
        assert_eq!(
            sfu.udp_local_addr().ip(),
            std::net::IpAddr::from([127, 0, 0, 1])
        );
        sfu.shutdown();
    }

    #[tokio::test]
    async fn test_signaling_state_is_shared() {
        let config = SfuConfig {
            udp_port: 0,
            udp_bind_ip: std::net::IpAddr::from([127, 0, 0, 1]),
            ..Default::default()
        };
        let sfu = SfuServer::new(config).await.unwrap();
        assert!(Arc::ptr_eq(&sfu.signaling_state(), &sfu.signaling_state()));
        sfu.shutdown();
    }

    #[tokio::test]
    async fn test_drop_releases_udp_port() {
        let config = SfuConfig {
            udp_port: 0,
            udp_bind_ip: std::net::IpAddr::from([127, 0, 0, 1]),
            ..Default::default()
        };
        let sfu = SfuServer::new(config).await.unwrap();
        let addr = sfu.udp_local_addr();
        drop(sfu);

        tokio::task::yield_now().await;
        std::net::UdpSocket::bind(addr).expect("udp port still bound");
    }

    #[test]
    fn bandwidth_estimation_and_its_pacer_are_off_unless_configured() {
        assert_eq!(sfu_rtc_config(None).bwe_initial_bitrate(), None);
        assert_eq!(
            sfu_rtc_config(Some(Bitrate::kbps(20_000))).bwe_initial_bitrate(),
            Some(Bitrate::kbps(20_000))
        );
    }

    #[test]
    fn test_sfu_answers_with_vp8_only() {
        use str0m::media::{Direction, MediaKind};
        let mut browser = RtcConfig::new().build();
        let mut changes = browser.sdp_api();
        changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
        let (offer, _pending) = changes.apply().unwrap();
        assert!(offer.to_sdp_string().contains("VP9"));

        let mut sfu = sfu_rtc_config(Some(Bitrate::kbps(1_000))).build();
        let answer = sfu.sdp_api().accept_offer(offer).unwrap().to_sdp_string();

        assert!(answer.contains("VP8/90000"));
        assert!(!answer.contains("VP9"));
        assert!(!answer.contains("H264"));
    }

    #[test]
    fn test_local_ufrag_is_the_one_in_the_answer() {
        use str0m::media::{Direction, MediaKind};
        let mut browser = RtcConfig::new().build();
        let mut changes = browser.sdp_api();
        changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        let (offer, _pending) = changes.apply().unwrap();

        let mut sfu = sfu_rtc_config(Some(Bitrate::kbps(1_000))).build();
        let answer = sfu.sdp_api().accept_offer(offer).unwrap().to_sdp_string();
        let ufrag = sfu.direct_api().local_ice_credentials().ufrag;

        assert!(answer.contains(&format!("a=ice-ufrag:{ufrag}\r\n")));
    }

    #[tokio::test]
    async fn test_last_peer_leaves_room_cleaned_up() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;

        a.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let rooms = ctx.hooks.rooms.read().await;
        assert!(
            !rooms.contains_key("r"),
            "room should be cleaned up when last peer leaves"
        );
    }

    #[tokio::test]
    async fn test_five_peers_join_and_see_each_other() {
        let ctx = TestCtx::new().await;
        let mut peers = Vec::new();
        let mut handles = Vec::new();

        for i in 1..=5u128 {
            let (mut p, h) = ctx.connect_peer();
            p.send(&SdpMessage::Join {
                participant: pid(i),
                room_id: "big".into(),
                display_name: Some(format!("P{i}")),
                token: None,
                protocol: None,
            });
            let ready = p.recv().await;
            match &ready {
                SdpMessage::Ready {
                    peers: existing, ..
                } => {
                    assert_eq!(
                        existing.len(),
                        (i - 1) as usize,
                        "peer {i} should see {prev} existing",
                        prev = i - 1
                    );
                }
                _ => panic!("expected Ready for peer {i}"),
            }
            for earlier in peers.iter_mut() {
                let earlier: &mut TestPeer = earlier;
                earlier.drain().await;
            }
            peers.push(p);
            handles.push(h);
        }
    }

    #[tokio::test]
    async fn test_sequential_join_leave_join() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;

        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await;
        a.recv().await;

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        a.drain().await;

        let (mut c, _hc) = ctx.connect_peer();
        c.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        let ready = c.recv().await;
        match &ready {
            SdpMessage::Ready { peers, .. } => {
                assert_eq!(peers.len(), 1);
                assert!(peers.contains(&pid(1)), "C should see A");
                assert!(!peers.contains(&pid(2)), "C should NOT see disconnected B");
            }
            _ => panic!("expected Ready"),
        }

        // A receives room_status with C (pid(3)) present
        let msg = a.recv().await;
        match &msg {
            SdpMessage::RoomStatus { participants, .. } => {
                assert!(
                    participants.iter().any(|p| p.id == pid(3)),
                    "C should be in room_status"
                );
            }
            _ => panic!("expected RoomStatus, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_rapid_connect_disconnect_cycle() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;

        for i in 2..=6u128 {
            let (mut p, _h) = ctx.connect_peer();
            p.send(&SdpMessage::Join {
                participant: pid(i),
                room_id: "r".into(),
                display_name: None,
                token: None,
                protocol: None,
            });
            p.recv().await;
            p.disconnect();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let msgs = a.drain().await;

        // Each peer's join and leave is reflected via room_status snapshots.
        // Verify that we received room_status messages showing each peer present then absent.
        for i in 2..=6u128 {
            let has_joined = msgs.iter().any(|m| {
                if let SdpMessage::RoomStatus { participants, .. } = m {
                    participants.iter().any(|p| p.id == pid(i))
                } else {
                    false
                }
            });
            let has_left = msgs.iter().any(|m| {
                if let SdpMessage::RoomStatus { participants, .. } = m {
                    !participants.iter().any(|p| p.id == pid(i))
                } else {
                    false
                }
            });
            assert!(has_joined, "missing room_status with pid({i}) present");
            assert!(has_left, "missing room_status without pid({i})");
        }
    }

    #[tokio::test]
    async fn test_muted_peer_disconnects() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        b.send(&SdpMessage::MuteAudio {
            from: pid(2),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        a.drain().await;

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let msgs = a.drain().await;
        let has_left = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        });
        assert!(
            has_left,
            "A should receive RoomStatus without B after disconnect"
        );
    }

    #[tokio::test]
    async fn test_mute_then_screen_share() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = b.drain().await;
        assert!(msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        }));

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = b.drain().await;
        assert!(
            msgs.iter()
                .any(|m| matches!(m, SdpMessage::ScreenShareStarted { .. })),
            "B should receive ScreenShareStarted even though A is muted"
        );
    }

    #[tokio::test]
    async fn test_screen_share_then_mute_then_unmute() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::UnmuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::ScreenShareStopped {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let msgs = b.drain().await;
        let types: Vec<&str> = msgs
            .iter()
            .map(|m| match m {
                SdpMessage::ScreenShareStarted { .. } => "screen_start",
                SdpMessage::ScreenShareStopped { .. } => "screen_stop",
                SdpMessage::RoomStatus { .. } => "room_status",
                _ => "other",
            })
            .collect();

        assert!(
            types.contains(&"screen_start"),
            "missing screen_start in {:?}",
            types
        );
        assert!(
            types.contains(&"room_status"),
            "missing room_status in {:?}",
            types
        );
        // Verify mute/unmute state in room_status snapshots
        let has_muted = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        });
        let has_unmuted = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants
                    .iter()
                    .any(|p| p.id == pid(1) && !p.audio_muted)
            } else {
                false
            }
        });
        assert!(has_muted, "missing room_status with audio_muted=true");
        assert!(has_unmuted, "missing room_status with audio_muted=false");
        assert!(
            types.contains(&"screen_stop"),
            "missing screen_stop in {:?}",
            types
        );
    }

    #[tokio::test]
    async fn test_video_config_then_disconnect() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        b.send(&SdpMessage::VideoConfigChanged {
            from: pid(2),
            room_id: "r".into(),
            width: 640,
            height: 480,
            fps: 15,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let msgs = a.drain().await;
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::VideoConfigChanged { width: 640, .. })));

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let msgs = a.drain().await;
        assert!(msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        }));
    }

    #[tokio::test]
    async fn test_video_config_change_multiple_times() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        for (w, h, f) in [(640, 480, 15), (1280, 720, 30), (1920, 1080, 60)] {
            a.send(&SdpMessage::VideoConfigChanged {
                from: pid(1),
                room_id: "r".into(),
                width: w,
                height: h,
                fps: f,
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let msgs = b.drain().await;
        let configs: Vec<(u32, u32, u32)> = msgs
            .iter()
            .filter_map(|m| match m {
                SdpMessage::VideoConfigChanged {
                    width, height, fps, ..
                } => Some((*width, *height, *fps)),
                _ => None,
            })
            .collect();
        assert_eq!(configs.len(), 3, "B should receive all 3 config changes");
        assert_eq!(
            configs[2],
            (1920, 1080, 60),
            "last config should be 1080p60"
        );
    }

    #[tokio::test]
    async fn test_different_rooms_isolated() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        join_and_register(&ctx, &mut b, pid(2), "room1").await;
        a.recv().await;

        join_and_register(&ctx, &mut c, pid(3), "room2").await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "room1".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        assert!(
            b_msgs.iter().any(|m| {
                if let SdpMessage::RoomStatus { participants, .. } = m {
                    participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
                } else {
                    false
                }
            }),
            "B should get RoomStatus with audio_muted for pid(1)"
        );

        let c_msgs = c.drain().await;
        let c_has_mute = c_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        });
        assert!(
            !c_has_mute,
            "C (different room) should NOT receive RoomStatus about room1"
        );
    }

    #[tokio::test]
    async fn test_screen_share_different_rooms_isolated() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r1").await;
        join_and_register(&ctx, &mut b, pid(2), "r1").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r2").await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r1".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let b_msgs = b.drain().await;
        assert!(b_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStarted { .. })));

        let c_msgs = c.drain().await;
        assert!(
            !c_msgs
                .iter()
                .any(|m| matches!(m, SdpMessage::ScreenShareStarted { .. })),
            "C (different room) should NOT get screen share"
        );
    }

    #[tokio::test]
    async fn test_late_joiner_gets_display_names() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: Some("Alice".into()),
            token: None,
            protocol: None,
        });
        a.recv().await;

        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: Some("Bob".into()),
            token: None,
            protocol: None,
        });
        let ready = b.recv().await;
        match &ready {
            SdpMessage::Ready {
                display_names,
                peers,
                ..
            } => {
                assert_eq!(peers.len(), 1);
                assert_eq!(
                    display_names.get(&pid(1).to_string()),
                    Some(&"Alice".to_string())
                );
            }
            _ => panic!("expected Ready"),
        }
    }

    #[tokio::test]
    async fn test_disconnect_while_sharing_and_muted() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r").await;
        a.recv().await;
        b.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        b.drain().await;
        c.drain().await;

        a.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let b_msgs = b.drain().await;
        let has_screen_stop = b_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStopped { from, .. } if *from == pid(1)));
        let has_left = b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(1))
            } else {
                false
            }
        });
        assert!(
            has_screen_stop,
            "B should get ScreenShareStopped, got: {:?}",
            b_msgs
        );
        assert!(
            has_left,
            "B should get RoomStatus without A, got: {:?}",
            b_msgs
        );

        let c_msgs = c.drain().await;
        let has_screen_stop = c_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStopped { from, .. } if *from == pid(1)));
        let has_left = c_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(1))
            } else {
                false
            }
        });
        assert!(
            has_screen_stop,
            "C should get ScreenShareStopped, got: {:?}",
            c_msgs
        );
        assert!(
            has_left,
            "C should get RoomStatus without A, got: {:?}",
            c_msgs
        );
    }

    #[tokio::test]
    async fn test_all_peers_disconnect_one_by_one() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await;
        a.recv().await;
        c.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        c.recv().await;
        a.recv().await;
        b.recv().await;

        c.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let a_msgs = a.drain().await;
        assert!(a_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        }));
        let b_msgs = b.drain().await;
        assert!(b_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        }));

        b.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let a_msgs = a.drain().await;
        assert!(a_msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        }));

        a.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let rooms = ctx.hooks.rooms.read().await;
        assert!(!rooms.contains_key("r"));
    }

    #[tokio::test]
    async fn test_simultaneous_disconnect_two_peers() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        b.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b.recv().await;
        a.recv().await;
        c.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        c.recv().await;
        a.recv().await;
        b.recv().await;

        b.disconnect();
        c.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let msgs = a.drain().await;
        let left_b = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        });
        let left_c = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        });
        assert!(left_b, "A should get RoomStatus without B");
        assert!(left_c, "A should get RoomStatus without C");
    }

    #[tokio::test]
    async fn test_mute_only_affects_muter() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r").await;
        a.recv().await;
        b.recv().await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        b.drain().await;
        c.drain().await;

        b.send(&SdpMessage::VideoConfigChanged {
            from: pid(2),
            room_id: "r".into(),
            width: 1280,
            height: 720,
            fps: 30,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let a_msgs = a.drain().await;
        assert!(
            a_msgs.iter().any(
                |m| matches!(m, SdpMessage::VideoConfigChanged { from, .. } if *from == pid(2))
            ),
            "A should still receive messages from non-muted B"
        );

        let c_msgs = c.drain().await;
        assert!(
            c_msgs.iter().any(
                |m| matches!(m, SdpMessage::VideoConfigChanged { from, .. } if *from == pid(2))
            ),
            "C should still receive messages from non-muted B"
        );
    }

    #[tokio::test]
    async fn test_two_peers_screen_share_simultaneously() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();
        let (mut c, _hc) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;
        join_and_register(&ctx, &mut c, pid(3), "r").await;
        a.recv().await;
        b.recv().await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        b.send(&SdpMessage::ScreenShareStarted {
            from: pid(2),
            room_id: "r".into(),
            track_id: 2,
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let c_msgs = c.drain().await;
        let from_a = c_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStarted { from, .. } if *from == pid(1)));
        let from_b = c_msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::ScreenShareStarted { from, .. } if *from == pid(2)));
        assert!(from_a, "C should see A's screen share");
        assert!(from_b, "C should see B's screen share");
    }

    #[tokio::test]
    async fn test_peer_reconnects_after_disconnect() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b1, _hb1) = ctx.connect_peer();

        a.send(&SdpMessage::Join {
            participant: pid(1),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        a.recv().await;
        b1.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        });
        b1.recv().await;
        a.recv().await;

        b1.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        a.drain().await;

        let (mut b2, _hb2) = ctx.connect_peer();
        b2.send(&SdpMessage::Join {
            participant: pid(2),
            room_id: "r".into(),
            display_name: Some("Bob v2".into()),
            token: None,
            protocol: None,
        });
        let ready = b2.recv().await;
        match &ready {
            SdpMessage::Ready { peers, .. } => {
                assert_eq!(peers.len(), 1);
                assert!(peers.contains(&pid(1)));
            }
            _ => panic!("expected Ready"),
        }

        // A receives room_status with B (pid(2)) present and display_name "Bob v2"
        let msg = a.recv().await;
        match &msg {
            SdpMessage::RoomStatus { participants, .. } => {
                let b_status = participants.iter().find(|p| p.id == pid(2));
                assert!(b_status.is_some(), "B should be in room_status");
                assert_eq!(b_status.unwrap().display_name.as_deref(), Some("Bob v2"));
            }
            _ => panic!("expected RoomStatus, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_rapid_mute_unmute_10_times() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        // Drain join-related messages (PeerJoined, RoomStatus from join)
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        a.drain().await;
        b.drain().await;

        for _ in 0..10 {
            a.send(&SdpMessage::MuteAudio {
                from: pid(1),
                room_id: "r".into(),
            });
            a.send(&SdpMessage::UnmuteAudio {
                from: pid(1),
                room_id: "r".into(),
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let msgs = b.drain().await;
        // Each mute/unmute now produces a RoomStatus. Count RoomStatus messages
        // where pid(1) is audio_muted=true and audio_muted=false respectively.
        let mutes = msgs
            .iter()
            .filter(|m| {
                if let SdpMessage::RoomStatus { participants, .. } = m {
                    participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
                } else {
                    false
                }
            })
            .count();
        let unmutes = msgs
            .iter()
            .filter(|m| {
                if let SdpMessage::RoomStatus { participants, .. } = m {
                    participants
                        .iter()
                        .any(|p| p.id == pid(1) && !p.audio_muted)
                } else {
                    false
                }
            })
            .count();
        assert_eq!(
            mutes, 10,
            "should receive 10 room_status with audio_muted=true"
        );
        assert_eq!(
            unmutes, 10,
            "should receive 10 room_status with audio_muted=false"
        );
    }

    #[tokio::test]
    async fn test_mute_in_room_alone() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let msgs = a.drain().await;
        assert!(!msgs
            .iter()
            .any(|m| matches!(m, SdpMessage::MuteAudio { .. })));
    }

    #[tokio::test]
    async fn test_screen_share_in_room_alone() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let msgs = a.drain().await;
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, SdpMessage::ScreenShareStarted { .. })),
            "A should NOT receive its own screen share"
        );
    }

    #[tokio::test]
    async fn test_full_lifecycle_all_features() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "r").await;
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        a.recv().await;

        a.send(&SdpMessage::VideoConfigChanged {
            from: pid(1),
            room_id: "r".into(),
            width: 1920,
            height: 1080,
            fps: 30,
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::ScreenShareStarted {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::MuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::UnmuteAudio {
            from: pid(1),
            room_id: "r".into(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::VideoConfigChanged {
            from: pid(1),
            room_id: "r".into(),
            width: 1280,
            height: 720,
            fps: 60,
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.send(&SdpMessage::ScreenShareStopped {
            from: pid(1),
            room_id: "r".into(),
            track_id: 1,
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        a.disconnect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let msgs = b.drain().await;
        let types: Vec<&str> = msgs
            .iter()
            .map(|m| match m {
                SdpMessage::VideoConfigChanged { .. } => "config",
                SdpMessage::ScreenShareStarted { .. } => "screen_start",
                SdpMessage::ScreenShareStopped { .. } => "screen_stop",
                SdpMessage::RoomStatus { .. } => "room_status",
                _ => "other",
            })
            .collect();

        assert!(types.contains(&"config"), "missing config in {:?}", types);
        assert!(
            types.contains(&"screen_start"),
            "missing screen_start in {:?}",
            types
        );
        // Mute/unmute state is now delivered via room_status snapshots
        assert!(
            types.contains(&"room_status"),
            "missing room_status in {:?}",
            types
        );
        // Verify the room_status messages contain the expected audio states
        let has_muted = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(1) && p.audio_muted)
            } else {
                false
            }
        });
        let has_unmuted = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants
                    .iter()
                    .any(|p| p.id == pid(1) && !p.audio_muted)
            } else {
                false
            }
        });
        assert!(has_muted, "missing room_status with audio_muted=true");
        assert!(has_unmuted, "missing room_status with audio_muted=false");
        assert!(
            types.contains(&"screen_stop"),
            "missing screen_stop in {:?}",
            types
        );
        // A's departure is notified via room_status (no longer PeerLeft)
        let has_a_gone = msgs.iter().any(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(1))
            } else {
                false
            }
        });
        assert!(has_a_gone, "missing room_status without A after disconnect");

        let config_count = types.iter().filter(|&&t| t == "config").count();
        assert_eq!(config_count, 2, "should have 2 config changes");

        let screen_stop_count = types.iter().filter(|&&t| t == "screen_stop").count();
        assert!(screen_stop_count >= 1, "should have at least 1 screen_stop");
    }

    // ── Reconnect ghost tile tests ────────────────────────────────

    #[tokio::test]
    async fn test_reconnect_new_uuid_does_not_see_ghost_tile() {
        // Simulate: user "bb" (pid=2) is in a room with "aaa" (pid=1).
        // "bb" refreshes → old WS drops, new WS connects with pid=3 (new UUID).
        // Before old disconnect handler runs, new pid=3 joins.
        // The Ready message for pid=3 must NOT include pid=2 (stale).
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b_old, _hb) = ctx.connect_peer();

        // Both join room.
        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        join_and_register(&ctx, &mut b_old, pid(2), "room1").await;
        a.drain().await; // clear peer_joined etc.

        // "bb" drops old WS (simulates tab close/refresh).
        b_old.disconnect();
        // Small yield so the channel close propagates.
        tokio::task::yield_now().await;

        // New "bb" connects with a new UUID before old disconnect handler runs.
        let (mut b_new, _hb2) = ctx.connect_peer();
        b_new.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "room1".into(),
            display_name: Some("bb".into()),
            token: None,
            protocol: None,
        });
        let ready = b_new.recv().await;
        match ready {
            SdpMessage::Ready { peers, .. } => {
                // pid=2 (old "bb") must NOT be in the peers list.
                assert!(
                    !peers.contains(&pid(2)),
                    "stale peer pid=2 should have been pruned, but peers = {:?}",
                    peers
                );
                // pid=1 ("aaa") should be present.
                assert!(
                    peers.contains(&pid(1)),
                    "active peer pid=1 should be in peers list"
                );
            }
            other => panic!("expected Ready, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_reconnect_room_status_ordering() {
        // When "bb" refreshes (UUID-2 → UUID-3), "aaa" (pid=1) must receive
        // a room_status WITHOUT the old bb before a room_status WITH the new bb,
        // so the frontend frees the transceiver slot before allocating a new one.
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b_old, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        join_and_register(&ctx, &mut b_old, pid(2), "room1").await;
        a.drain().await;

        // "bb" drops old WS.
        b_old.disconnect();
        tokio::task::yield_now().await;

        // New "bb" joins with a new UUID.
        let (mut b_new, _hb2) = ctx.connect_peer();
        b_new.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "room1".into(),
            display_name: Some("bb".into()),
            token: None,
            protocol: None,
        });
        b_new.recv_skip_status().await;

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Collect all messages "aaa" received.
        let msgs = a.drain().await;

        // Find first room_status without old bb (pid=2), then first with new bb (pid=3).
        let without_old = msgs.iter().position(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                !participants.iter().any(|p| p.id == pid(2))
            } else {
                false
            }
        });
        let with_new = msgs.iter().position(|m| {
            if let SdpMessage::RoomStatus { participants, .. } = m {
                participants.iter().any(|p| p.id == pid(3))
            } else {
                false
            }
        });
        assert!(
            without_old.is_some(),
            "aaa should receive room_status without old bb, got: {:?}",
            msgs
        );
        assert!(
            with_new.is_some(),
            "aaa should receive room_status with new bb, got: {:?}",
            msgs
        );
        assert!(
            without_old.unwrap() <= with_new.unwrap(),
            "room_status without old bb must arrive BEFORE/WITH room_status with new bb"
        );
    }

    #[tokio::test]
    async fn test_prune_stale_does_not_remove_active_peers() {
        // Verify that prune_stale only removes closed connections,
        // not active ones.
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        let (mut b, _hb) = ctx.connect_peer();

        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        join_and_register(&ctx, &mut b, pid(2), "room1").await;
        a.drain().await;
        b.drain().await;

        // Third peer joins — both pid=1 and pid=2 should appear (neither is stale).
        let (mut c, _hc) = ctx.connect_peer();
        c.send(&SdpMessage::Join {
            participant: pid(3),
            room_id: "room1".into(),
            display_name: Some("cc".into()),
            token: None,
            protocol: None,
        });
        let ready = c.recv().await;
        match ready {
            SdpMessage::Ready { peers, .. } => {
                assert!(peers.contains(&pid(1)), "pid=1 should be present");
                assert!(peers.contains(&pid(2)), "pid=2 should be present");
                assert_eq!(peers.len(), 2);
            }
            other => panic!("expected Ready, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_connection_closed_after_too_many_messages_before_join() {
        let ctx = TestCtx::new().await;
        let (peer, handle) = ctx.connect_peer();
        for _ in 0..9 {
            peer.send(&SdpMessage::MuteAudio {
                from: pid(1),
                room_id: "room1".into(),
            });
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("connection must be closed")
            .unwrap();
    }

    #[tokio::test]
    async fn test_oversized_chat_is_rejected_and_not_stored() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        a.drain().await;

        a.send(&SdpMessage::ChatMessage {
            from: pid(1),
            room_id: "room1".into(),
            display_name: None,
            content: "x".repeat(crate::signaling::engine::MAX_CHAT_CONTENT_BYTES + 1),
            timestamp: 0,
            encrypted: false,
            key_id: None,
        });
        match a.recv_skip_status().await {
            SdpMessage::Error { code, .. } => assert_eq!(code, 413),
            other => panic!("expected Error, got {:?}", other),
        }
        let st = ctx.state.read().await;
        assert!(st.room("room1").unwrap().chat_history().is_empty());
    }

    #[tokio::test]
    async fn chat_size_is_measured_after_json_escaping() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "room1").await;
        a.drain().await;
        let chat = |content: String| SdpMessage::ChatMessage {
            from: pid(1),
            room_id: "room1".into(),
            display_name: None,
            content,
            timestamp: 0,
            encrypted: false,
            key_id: None,
        };
        let limit = crate::signaling::engine::MAX_CHAT_CONTENT_BYTES;

        a.send(&chat("\u{1}".repeat(limit)));
        match a.recv_skip_status().await {
            SdpMessage::Error { code, .. } => assert_eq!(code, 413),
            other => panic!("expected Error, got {:?}", other),
        }
        a.send(&chat("x".repeat(limit)));
        match a.recv_skip_status().await {
            SdpMessage::ChatMessage { content, .. } => assert_eq!(content.len(), limit),
            other => panic!("expected ChatMessage, got {:?}", other),
        }
        let st = ctx.state.read().await;
        let history = st.room("room1").unwrap().chat_history();
        assert_eq!(history.len(), 1);
        assert!(history[0].len() < limit + 512);
    }

    #[cfg(feature = "recording")]
    #[tokio::test]
    async fn closing_a_room_drops_its_idle_tap() {
        let ctx = TestCtx::new().await;
        let taps = ctx.hooks.taps();

        let (mut a, ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        room_tap(&taps, "r");
        a.disconnect();
        tokio::time::timeout(std::time::Duration::from_secs(2), ha)
            .await
            .unwrap()
            .unwrap();
        assert!(!taps.contains_key("r"));

        let (mut b, hb) = ctx.connect_peer();
        join_and_register(&ctx, &mut b, pid(2), "r").await;
        let (tx, _rx) = mpsc::channel(8);
        assert!(room_tap(&taps, "r").install(tap::TapSender::new(
            tx,
            Arc::new(crate::sfu::tap::TapDrops::default()),
            "r"
        )));
        b.disconnect();
        tokio::time::timeout(std::time::Duration::from_secs(2), hb)
            .await
            .unwrap()
            .unwrap();
        assert!(!ctx.hooks.rooms.read().await.contains_key("r"));
        assert!(taps.contains_key("r"));
    }

    fn ice(candidate: String) -> SdpMessage {
        SdpMessage::IceCandidate {
            from: pid(1),
            to: pid(1),
            room_id: "r".into(),
            candidate,
            sdp_mid: None,
            sdp_mline_index: None,
        }
    }

    async fn forwarded_candidates(
        ctx: &TestCtx,
        candidates: &[String],
    ) -> Vec<std::net::SocketAddr> {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (ws_tx, _ws_rx) = WsSink::channel(8);
        ctx.hooks.sessions.write().await.insert(
            pid(1),
            PeerSession {
                has_media_task: true,
                current_room_id: Some("r".into()),
                remote_candidates: HashSet::new(),
            },
        );
        ctx.hooks.all_peers.write().await.insert(
            pid(1),
            SfuPeer {
                cmd_tx,
                ws_tx: ws_tx.clone(),
                gen: 1,
                audio_inflight: Arc::default(),
                video_inflight: Arc::default(),
                udp_inflight: Arc::default(),
            },
        );
        for c in candidates {
            ctx.hooks
                .on_message(&ice(c.clone()), "", pid(1), &ws_tx, &ctx.state)
                .await;
        }
        let mut out = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let PeerCmd::IceCandidate(c) = cmd {
                out.push(c.addr());
            }
        }
        out
    }

    fn host(addr: &str) -> String {
        let a: std::net::SocketAddr = addr.parse().unwrap();
        format!(
            "candidate:1 1 udp 2130706431 {} {} typ host",
            a.ip(),
            a.port()
        )
    }

    #[tokio::test]
    async fn client_candidates_on_internal_addresses_are_refused() {
        let ctx = TestCtx::new().await;
        let candidates: Vec<String> = [
            "127.0.0.1:5000",
            "169.254.10.1:5000",
            "0.0.0.0:5000",
            "224.0.0.251:5000",
            "255.255.255.255:5000",
            "[::1]:5000",
            "[fe80::1]:5000",
            "[::]:5000",
            "[ff02::1]:5000",
            "[::ffff:127.0.0.1]:5000",
            "10.0.0.5:5000",
            "192.168.1.10:5000",
            "172.16.0.9:5000",
            "[fd00::1]:5000",
            "203.0.113.5:5000",
            "[2001:db8::5]:5000",
        ]
        .iter()
        .map(|a| host(a))
        .collect();
        let got = forwarded_candidates(&ctx, &candidates).await;
        assert_eq!(
            got,
            vec![
                "203.0.113.5:5000".parse().unwrap(),
                "[2001:db8::5]:5000".parse().unwrap()
            ]
        );
    }

    #[tokio::test]
    async fn private_client_candidates_pass_when_allowed() {
        let mut ctx = TestCtx::new().await;
        Arc::get_mut(&mut ctx.hooks).unwrap().allow_private_ice = true;
        let candidates: Vec<String> = ["10.0.0.5:5000", "[fd00::1]:5000", "127.0.0.1:5000"]
            .iter()
            .map(|a| host(a))
            .collect();
        let got = forwarded_candidates(&ctx, &candidates).await;
        assert_eq!(
            got,
            vec![
                "10.0.0.5:5000".parse().unwrap(),
                "[fd00::1]:5000".parse().unwrap()
            ]
        );
    }

    #[tokio::test]
    async fn client_candidates_are_capped_per_session() {
        let ctx = TestCtx::new().await;
        let candidates: Vec<String> = (0..40)
            .map(|i| host(&format!("203.0.113.5:{}", 5000 + i)))
            .collect();
        let got = forwarded_candidates(&ctx, &candidates).await;
        assert_eq!(got.len(), 32);
    }

    #[tokio::test]
    async fn renegotiation_offer_drops_internal_candidates() {
        let ctx = TestCtx::new().await;
        let (mut a, _ha) = ctx.connect_peer();
        join_and_register(&ctx, &mut a, pid(1), "r").await;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (_, peers, _, _) = ctx.hooks.room_media_for(&pid(1)).await.unwrap();
        peers.write().await.get_mut(&pid(1)).unwrap().cmd_tx = cmd_tx;
        let seen = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let PeerCmd::RenegotiationOffer { sdp, reply_tx } = cmd {
                    let _ = reply_tx.send("v=0".into());
                    return sdp;
                }
            }
            String::new()
        });
        a.drain().await;

        let offer = format!(
            "v=0\r\na={}\r\na={}\r\na={}\r\na=mid:0\r\n",
            host("127.0.0.1:6379"),
            host("169.254.169.254:80"),
            host("203.0.113.5:5000"),
        );
        a.send(&SdpMessage::Offer {
            from: pid(1),
            to: None,
            room_id: "r".into(),
            sdp: offer,
        });

        let sdp = seen.await.unwrap();
        assert_eq!(
            sdp,
            format!("v=0\r\na={}\r\na=mid:0\r\n", host("203.0.113.5:5000"))
        );
    }

    #[tokio::test]
    async fn offer_candidates_share_the_session_cap() {
        let ctx = TestCtx::new().await;
        ctx.hooks.sessions.write().await.insert(
            pid(1),
            PeerSession {
                has_media_task: true,
                current_room_id: Some("r".into()),
                remote_candidates: HashSet::new(),
            },
        );
        let offer: String = (0..40)
            .map(|i| format!("a={}\r\n", host(&format!("203.0.113.5:{}", 5000 + i))))
            .collect();
        let first = ctx
            .hooks
            .filter_offer_candidates(pid(1), &offer, true)
            .await;
        assert_eq!(first.lines().count(), 32);
        let again = ctx
            .hooks
            .filter_offer_candidates(pid(1), &offer, false)
            .await;
        assert_eq!(again, first);
        let fresh = ctx
            .hooks
            .filter_offer_candidates(pid(1), &offer, true)
            .await;
        assert_eq!(fresh, first);
    }
}
