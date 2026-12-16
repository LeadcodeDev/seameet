use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;

use crate::domain::{Admission, ParticipantId, SeaMeetError};
use crate::sfu::{SfuConfig, SfuServer};
use crate::signaling::engine::{
    run_connection, Eviction, RateLimit, SignalingHooks, SignalingState,
};
use crate::signaling::message::ParticipantStatus;
#[cfg(feature = "tungstenite")]
use crate::signaling::transport::TransportListener;
use crate::signaling::transport::{ConnectionContext, IncomingConnection};
#[cfg(feature = "tungstenite")]
use crate::signaling::ws_listener::WsListener;
use crate::signaling::SdpMessage;
use tokio::sync::{broadcast, watch, RwLock};
use tokio::task::JoinSet;

#[cfg(feature = "system-apps")]
use crate::apps::{Fingerprint, SystemApps, SystemIdentityKey};
#[cfg(feature = "recording")]
use crate::domain::RecordingId;
#[cfg(feature = "recording")]
use crate::recording::{
    self, Manifest, RecorderDeps, RecorderFactory, RecordingError, RecordingSink, Recordings,
};
use crate::server_event::ServerEvent;
use crate::server_stats::ServerStats;

const DEFAULT_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(feature = "recording")]
const DEFAULT_RECORDING_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

// ── Closure type aliases ─────────────────────────────────────────────

/// What `on_authenticate` receives for a join.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthRequest {
    /// Room the client asks to join.
    pub room_id: String,
    /// Token the client sent with its join.
    pub token: Option<String>,
    /// Peer address of the connection, when the transport knows it.
    pub remote_addr: Option<std::net::SocketAddr>,
}

type AuthFn = Box<
    dyn Fn(AuthRequest) -> Pin<Box<dyn Future<Output = Result<Admission, String>> + Send>>
        + Send
        + Sync,
>;

type RateCheckFn =
    Box<dyn Fn(ParticipantId) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

type ConnectionFn = Arc<
    dyn Fn(IncomingConnection, ConnectionHandler) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Stops a running [`SeaMeetServer`]. Cheap to clone; `shutdown` is idempotent.
#[derive(Clone)]
pub struct ShutdownHandle {
    tx: Arc<watch::Sender<bool>>,
}

impl ShutdownHandle {
    fn new() -> Self {
        Self {
            tx: Arc::new(watch::channel(false).0),
        }
    }

    /// Requests shutdown. Calling it more than once has no further effect.
    pub fn shutdown(&self) {
        self.tx.send_replace(true);
    }

    /// Whether shutdown was requested. True from the first call to
    /// [`Self::shutdown`], while the server drains and after it stopped.
    pub fn is_shutdown(&self) -> bool {
        *self.tx.borrow()
    }

    async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|stopped| *stopped).await;
    }
}

/// Reads [`ServerStats`] from a server, including one that is running.
#[derive(Clone)]
pub struct StatsHandle {
    hooks: Arc<ClosureHooks<SfuServer>>,
    state: Arc<RwLock<SignalingState>>,
}

impl StatsHandle {
    /// A snapshot of the server counters and room occupancy.
    pub async fn stats(&self) -> ServerStats {
        let (rooms, participants) = self.state.read().await.occupancy();
        self.hooks.inner.counters().snapshot(rooms, participants)
    }
}

/// Runs the default SFU signaling flow for connections accepted by the host.
#[derive(Clone)]
pub struct ConnectionHandler {
    hooks: Arc<ClosureHooks<SfuServer>>,
    state: Arc<RwLock<SignalingState>>,
    shutdown: ShutdownHandle,
}

impl ConnectionHandler {
    /// Drives `conn` through the SFU flow. Returns when the connection ends.
    /// Once the server shuts down the connection is sent an error, closed and
    /// reported as disconnected.
    pub async fn handle(&self, conn: IncomingConnection) {
        if self.shutdown.is_shutdown() {
            return;
        }
        run_connection(
            conn,
            Arc::clone(&self.state),
            Arc::clone(&self.hooks),
            self.shutdown.wait(),
        )
        .await
    }
}

/// A room and its participants at one instant.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RoomInfo {
    /// The room id.
    pub id: String,
    /// The participants in the room.
    pub participants: Vec<ParticipantStatus>,
}

/// A cloneable handle to inspect and moderate rooms of a server.
#[derive(Clone)]
pub struct RoomControl {
    state: Arc<RwLock<SignalingState>>,
}

impl RoomControl {
    /// Snapshots all open rooms.
    pub async fn rooms(&self) -> Vec<RoomInfo> {
        self.state
            .read()
            .await
            .rooms()
            .map(|(id, room)| RoomInfo {
                id: id.to_owned(),
                participants: room.participants_snapshot(),
            })
            .collect()
    }

    /// Asks a participant to disconnect from a room; `false` if it is not connected there.
    pub async fn kick(&self, room_id: &str, participant: ParticipantId) -> bool {
        self.state
            .write()
            .await
            .evict(&participant, room_id, Eviction::Kicked)
    }

    /// Disconnects every participant of a room and returns how many were told to leave.
    pub async fn close_room(&self, room_id: &str) -> usize {
        self.state.write().await.close_room(room_id)
    }
}

const DEFAULT_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DEFAULT_RATE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

// ── ClosureHooks<H> ─────────────────────────────────────────────────

pub(crate) struct ClosureHooks<H: SignalingHooks> {
    inner: Arc<H>,
    auth_fn: Option<AuthFn>,
    rate_fn: Option<RateCheckFn>,
    rate_limit: Option<RateLimit>,
    event_tx: broadcast::Sender<ServerEvent>,
    message_tx: broadcast::Sender<ServerEvent>,
    rejection_tx: broadcast::Sender<ServerEvent>,
    max_room_members: Option<usize>,
    max_chat_history: Option<usize>,
    max_room_id_len: Option<usize>,
    max_display_name_len: Option<usize>,
    require_e2ee: bool,
    e2ee_join_timeout: Option<std::time::Duration>,
    auth_timeout: std::time::Duration,
    rate_check_timeout: std::time::Duration,
}

impl<H: SignalingHooks> SignalingHooks for ClosureHooks<H> {
    async fn on_authenticate(
        &self,
        participant: ParticipantId,
        room_id: &str,
        token: Option<&str>,
        context: &ConnectionContext,
    ) -> Result<Admission, String> {
        let hook = async {
            match &self.auth_fn {
                Some(f) => {
                    f(AuthRequest {
                        room_id: room_id.to_owned(),
                        token: token.map(str::to_owned),
                        remote_addr: context.remote_addr,
                    })
                    .await
                }
                None => {
                    self.inner
                        .on_authenticate(participant, room_id, token, context)
                        .await
                }
            }
        };
        let result = tokio::time::timeout(self.auth_timeout, hook)
            .await
            .unwrap_or_else(|_| Err("authentication timed out".to_owned()));
        let result = match result {
            Ok(Admission {
                identity: Some(identity),
                ..
            }) if identity != participant => Err("participant id does not match token".to_owned()),
            other => other,
        };

        if let Err(ref reason) = result {
            let _ = self.rejection_tx.send(ServerEvent::AuthRejected {
                participant,
                room_id: room_id.to_owned(),
                reason: reason.clone(),
            });
        }

        result
    }

    async fn on_rate_check(&self, pid: ParticipantId) -> bool {
        let allowed = if let Some(f) = &self.rate_fn {
            match tokio::time::timeout(self.rate_check_timeout, f(pid)).await {
                Ok(allowed) => allowed,
                Err(_) => {
                    tracing::warn!(participant = %pid, "rate check timed out, message refused");
                    false
                }
            }
        } else {
            self.inner.on_rate_check(pid).await
        };

        if !allowed {
            let _ = self
                .rejection_tx
                .send(ServerEvent::RateLimited { participant: pid });
        }

        allowed
    }

    async fn on_message(
        &self,
        sdp: &SdpMessage,
        raw: &str,
        pid: ParticipantId,
        self_tx: &crate::signaling::engine::WsSink,
        state: &Arc<RwLock<SignalingState>>,
    ) -> bool {
        let suppressed = self.inner.on_message(sdp, raw, pid, self_tx, state).await;

        if self.message_tx.receiver_count() > 0 {
            let _ = self.message_tx.send(ServerEvent::MessageReceived {
                participant: pid,
                message_type: sdp.kind().to_owned(),
            });
        }

        suppressed
    }

    fn on_joined(&self, pid: ParticipantId, room_id: &str, room_created: bool) {
        self.inner.on_joined(pid, room_id, room_created);
        if room_created {
            let _ = self.event_tx.send(ServerEvent::RoomCreated {
                room_id: room_id.to_owned(),
            });
        }
        let _ = self.event_tx.send(ServerEvent::PeerConnected {
            participant: pid,
            room_id: room_id.to_owned(),
        });
    }

    async fn on_disconnect(
        &self,
        pid: ParticipantId,
        affected_rooms: &[(String, bool)],
        state: &Arc<RwLock<SignalingState>>,
    ) {
        self.inner.on_disconnect(pid, affected_rooms, state).await;

        // A connection whose join was refused was never announced.
        if !affected_rooms.is_empty() {
            let rooms: Vec<String> = affected_rooms.iter().map(|(r, _)| r.clone()).collect();
            let _ = self.event_tx.send(ServerEvent::PeerDisconnected {
                participant: pid,
                rooms,
            });
        }

        for (room_id, emptied) in affected_rooms {
            if *emptied {
                let _ = self.event_tx.send(ServerEvent::RoomDestroyed {
                    room_id: room_id.clone(),
                });
            }
        }
    }

    fn max_room_members(&self) -> usize {
        self.max_room_members
            .unwrap_or_else(|| self.inner.max_room_members())
    }

    fn max_chat_history(&self) -> usize {
        self.max_chat_history
            .unwrap_or_else(|| self.inner.max_chat_history())
    }

    fn max_room_id_len(&self) -> usize {
        self.max_room_id_len
            .unwrap_or_else(|| self.inner.max_room_id_len())
    }

    fn max_display_name_len(&self) -> usize {
        self.max_display_name_len
            .unwrap_or_else(|| self.inner.max_display_name_len())
    }

    fn require_e2ee(&self) -> bool {
        self.require_e2ee
    }

    fn rate_limit(&self) -> Option<RateLimit> {
        self.rate_limit
    }

    fn e2ee_join_timeout(&self) -> std::time::Duration {
        self.e2ee_join_timeout
            .unwrap_or_else(|| self.inner.e2ee_join_timeout())
    }
}

// ── SeaMeetServerBuilder ─────────────────────────────────────────────

/// Configures and builds a [`SeaMeetServer`].
pub struct SeaMeetServerBuilder {
    #[cfg(feature = "tungstenite")]
    ws_addr: String,
    udp_port: u16,
    udp_bind_ip: Option<IpAddr>,
    host_ip: Option<IpAddr>,
    public_ip: Option<IpAddr>,
    local_only: bool,
    bwe_kbps: Option<u32>,
    allow_private_ice_candidates: bool,
    udp_recv_buffer_size: Option<usize>,
    udp_send_buffer_size: Option<usize>,
    auth_fn: Option<AuthFn>,
    rate_fn: Option<RateCheckFn>,
    rate_limit: Option<RateLimit>,
    allow_unauth_joins: bool,
    max_room_members: Option<usize>,
    max_rooms: Option<usize>,
    max_chat_history: Option<usize>,
    max_room_id_len: Option<usize>,
    max_display_name_len: Option<usize>,
    event_capacity: usize,
    connection_fn: Option<ConnectionFn>,
    require_e2ee: bool,
    e2ee_join_timeout: Option<std::time::Duration>,
    auth_timeout: std::time::Duration,
    rate_check_timeout: std::time::Duration,
    #[cfg(feature = "tungstenite")]
    listener: bool,
    #[cfg(feature = "tungstenite")]
    max_connections: usize,
    #[cfg(feature = "tungstenite")]
    max_connections_per_ip: Option<usize>,
    #[cfg(feature = "tungstenite")]
    max_message_size: usize,
    shutdown_grace: std::time::Duration,
    #[cfg(feature = "recording")]
    recording_shutdown_grace: std::time::Duration,
    #[cfg(feature = "system-apps")]
    system_identity_key: Option<SystemIdentityKey>,
    #[cfg(feature = "recording")]
    recorder: Option<RecorderFactory>,
}

impl SeaMeetServerBuilder {
    fn new() -> Self {
        Self {
            #[cfg(feature = "tungstenite")]
            ws_addr: "0.0.0.0:3001".to_owned(),
            udp_port: 10000,
            udp_bind_ip: None,
            host_ip: None,
            public_ip: None,
            local_only: false,
            bwe_kbps: None,
            allow_private_ice_candidates: false,
            udp_recv_buffer_size: None,
            udp_send_buffer_size: None,
            auth_fn: None,
            rate_fn: None,
            rate_limit: Some(RateLimit::default()),
            allow_unauth_joins: false,
            max_room_members: None,
            max_rooms: None,
            max_chat_history: None,
            max_room_id_len: None,
            max_display_name_len: None,
            event_capacity: 256,
            connection_fn: None,
            require_e2ee: false,
            e2ee_join_timeout: None,
            auth_timeout: DEFAULT_AUTH_TIMEOUT,
            rate_check_timeout: DEFAULT_RATE_CHECK_TIMEOUT,
            #[cfg(feature = "tungstenite")]
            listener: true,
            #[cfg(feature = "tungstenite")]
            max_connections: crate::signaling::ws_listener::DEFAULT_MAX_CONNECTIONS,
            #[cfg(feature = "tungstenite")]
            max_connections_per_ip: Some(
                crate::signaling::ws_listener::DEFAULT_MAX_CONNECTIONS_PER_IP,
            ),
            #[cfg(feature = "tungstenite")]
            max_message_size: crate::signaling::ws_listener::DEFAULT_MAX_MESSAGE_SIZE,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            #[cfg(feature = "recording")]
            recording_shutdown_grace: DEFAULT_RECORDING_SHUTDOWN_GRACE,
            #[cfg(feature = "system-apps")]
            system_identity_key: None,
            #[cfg(feature = "recording")]
            recorder: None,
        }
    }

    // ── Transport ────────────────────────────────────────────────────

    /// Address of the WebSocket listener. Default: `0.0.0.0:3001`.
    #[cfg(feature = "tungstenite")]
    pub fn ws_addr(mut self, addr: impl Into<String>) -> Self {
        self.ws_addr = addr.into();
        self
    }

    /// Caps simultaneously open WebSocket connections on the listener.
    /// Default: 10 000.
    #[cfg(feature = "tungstenite")]
    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = max;
        self
    }

    /// Caps connections open at once from one IP address on the listener;
    /// `None` removes the cap. Default: 128. Behind a reverse proxy every
    /// connection has the proxy's address: limit per client at the proxy and
    /// pass `None`.
    #[cfg(feature = "tungstenite")]
    pub fn max_connections_per_ip(mut self, max: Option<usize>) -> Self {
        self.max_connections_per_ip = max;
        self
    }

    /// Largest WebSocket message a client may send on the listener, in
    /// bytes. A larger one gets error 413 and the connection is closed with
    /// code 1009. Default: 256 KiB, enough for an offer with every codec in a
    /// room of 40. Must be at least 1.
    #[cfg(feature = "tungstenite")]
    pub fn max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes;
        self
    }

    /// How long connections get to close after shutdown is requested
    /// before their tasks are aborted. Default: 5 seconds.
    pub fn shutdown_grace(mut self, grace: std::time::Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// How long active recordings get to stop and finalise after shutdown
    /// is requested, independently of [`Self::shutdown_grace`]. A recording
    /// that is not finalised in time keeps its manifest in the `recording`
    /// state. Default: 30 seconds.
    #[cfg(feature = "recording")]
    pub fn recording_shutdown_grace(mut self, grace: std::time::Duration) -> Self {
        self.recording_shutdown_grace = grace;
        self
    }

    /// Do not bind a TCP listener. The host accepts connections itself and
    /// hands them to [`SeaMeetServer::connection_handler`]. The UDP media
    /// socket is still bound.
    #[cfg_attr(not(feature = "tungstenite"), allow(unused_mut))]
    pub fn without_listener(mut self) -> Self {
        #[cfg(feature = "tungstenite")]
        {
            self.listener = false;
        }
        self
    }

    /// UDP port of the media socket. Default: 10000.
    pub fn udp_port(mut self, port: u16) -> Self {
        self.udp_port = port;
        self
    }

    /// Address the UDP media socket binds to. Default: `0.0.0.0`.
    pub fn udp_bind_ip(mut self, ip: IpAddr) -> Self {
        self.udp_bind_ip = Some(ip);
        self
    }

    /// Local address advertised as the ICE host candidate. Default: the
    /// `udp_bind_ip` when it is a specific address, otherwise `127.0.0.1`.
    pub fn host_ip(mut self, ip: IpAddr) -> Self {
        self.host_ip = Some(ip);
        self
    }

    /// Public address advertised as an extra ICE candidate, for a server
    /// behind NAT. The library never reads it from the environment.
    pub fn public_ip(mut self, ip: IpAddr) -> Self {
        self.public_ip = Some(ip);
        self
    }

    /// Accepts advertising `127.0.0.1` as the only ICE candidate, for local
    /// development. Without it, [`Self::build`] fails when neither
    /// [`Self::host_ip`], [`Self::public_ip`] nor a specific
    /// [`Self::udp_bind_ip`] is set, because remote clients could not connect.
    pub fn local_only(mut self) -> Self {
        self.local_only = true;
        self
    }

    /// Enables send-side bandwidth estimation, starting at `kbps`, and the
    /// `bwe_update` message that reports the estimate to each participant.
    /// Off by default. While it is on, str0m paces the video sent to each
    /// receiver at 1.1 times this rate, so video beyond it queues and falls
    /// behind audio: with 800 kbit/s per sender, `8000` holds up to about 11
    /// senders per receiver.
    pub fn bwe_kbps(mut self, kbps: u32) -> Self {
        self.bwe_kbps = Some(kbps);
        self
    }

    /// Accepts remote ICE candidates in private address ranges. Default: off.
    pub fn allow_private_ice_candidates(mut self, allow: bool) -> Self {
        self.allow_private_ice_candidates = allow;
        self
    }

    /// Requested size in bytes of the UDP socket receive buffer. Default: the OS value.
    pub fn udp_recv_buffer_size(mut self, bytes: usize) -> Self {
        self.udp_recv_buffer_size = Some(bytes);
        self
    }

    /// Requested size in bytes of the UDP socket send buffer. Default: the OS value.
    pub fn udp_send_buffer_size(mut self, bytes: usize) -> Self {
        self.udp_send_buffer_size = Some(bytes);
        self
    }

    // ── Limits ───────────────────────────────────────────────────────

    /// Caps participants per room. Default: 25.
    pub fn max_room_members(mut self, n: usize) -> Self {
        self.max_room_members = Some(n);
        self
    }

    /// Caps the number of rooms open at once: a join that would create one
    /// more is refused with error 503. Default: no cap beyond
    /// `max_connections`. Must be at least 1.
    pub fn max_rooms(mut self, n: usize) -> Self {
        self.max_rooms = Some(n);
        self
    }

    /// Chat messages kept per room for late joiners. `0` keeps none.
    pub fn max_chat_history(mut self, n: usize) -> Self {
        self.max_chat_history = Some(n);
        self
    }

    /// Caps the room id length in characters. Default: 64.
    pub fn max_room_id_len(mut self, n: usize) -> Self {
        self.max_room_id_len = Some(n);
        self
    }

    /// Caps the display name length in characters. Default: 64.
    pub fn max_display_name_len(mut self, n: usize) -> Self {
        self.max_display_name_len = Some(n);
        self
    }

    // ── Events ───────────────────────────────────────────────────────

    /// Events buffered per [`SeaMeetServer::events`] and
    /// [`SeaMeetServer::message_events`] receiver. Must be at least 1.
    pub fn event_capacity(mut self, cap: usize) -> Self {
        self.event_capacity = cap;
        self
    }

    // ── Security (closures) ──────────────────────────────────────────

    /// Authenticates each `join` from its room and token. Return an
    /// [`Admission`]: its `identity` is `Some(id)` when the token proves an
    /// identity (the join is refused unless the client used that participant
    /// id) or `None` for an anonymous join, and it also carries the display
    /// name and [`Role`](crate::Role) to grant. Return `Err(reason)` to
    /// refuse the join with a 401.
    pub fn on_authenticate<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(AuthRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Admission, String>> + Send + 'static,
    {
        self.auth_fn = Some(Box::new(move |req| Box::pin(f(req))));
        self
    }

    /// How long [`Self::on_authenticate`] may take. Default: 5 seconds.
    pub fn auth_timeout(mut self, dur: std::time::Duration) -> Self {
        self.auth_timeout = dur;
        self
    }

    /// Called for every message after the join, on top of
    /// [`Self::rate_limit`]. Return `false` to refuse the message with a
    /// 429. A call that takes longer than [`Self::rate_check_timeout`]
    /// refuses the message.
    pub fn on_rate_check<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(ParticipantId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.rate_fn = Some(Box::new(move |pid| Box::pin(f(pid))));
        self
    }

    /// How long [`Self::on_rate_check`] may take. Default: 1 second.
    pub fn rate_check_timeout(mut self, dur: std::time::Duration) -> Self {
        self.rate_check_timeout = dur;
        self
    }

    /// Per-participant message rate limit; `None` disables it. Default: 100 burst, 20 per second.
    pub fn rate_limit(mut self, limit: Option<RateLimit>) -> Self {
        self.rate_limit = limit;
        self
    }

    /// Require every participant to announce an E2EE key. When enabled, each
    /// peer must send a well-formed `e2ee_public_key` for its own room within
    /// [`Self::e2ee_join_timeout`] of its `Join`, or it is disconnected with
    /// `403 e2ee_required`.
    ///
    /// This does not prove media is encrypted: the SFU forwards RTP without
    /// inspecting it, so a client can announce a key and still send clear media.
    pub fn require_e2ee(mut self, required: bool) -> Self {
        self.require_e2ee = required;
        self
    }

    /// Override the grace period peers have to publish their E2EE public
    /// key after `Join`. Defaults to 5 seconds. Only consulted when
    /// [`Self::require_e2ee`] is true.
    pub fn e2ee_join_timeout(mut self, dur: std::time::Duration) -> Self {
        self.e2ee_join_timeout = Some(dur);
        self
    }

    /// Explicitly opt out of authentication. Use this only for local
    /// development, tests, or trusted-network deployments.
    ///
    /// `build()` refuses to construct a server without either
    /// `on_authenticate` or this opt-in, to avoid silently shipping
    /// open rooms. When this flag is set, `build()` logs a loud warning.
    pub fn allow_unauthenticated_joins(mut self) -> Self {
        self.allow_unauth_joins = true;
        self
    }

    // ── Connection handler ─────────────────────────────────────────────

    /// Replace the per-connection logic. The closure receives the accepted
    /// connection and a [`ConnectionHandler`]; call
    /// [`ConnectionHandler::handle`] to run the default SFU flow, or skip it
    /// to take over the connection entirely.
    pub fn on_connection<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(IncomingConnection, ConnectionHandler) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.connection_fn = Some(Arc::new(move |conn, handler| Box::pin(f(conn, handler))));
        self
    }

    /// Identity key that signs the E2EE announcements of attached apps.
    /// Default: a key generated at `build()`, so the fingerprint changes on
    /// each restart.
    #[cfg(feature = "system-apps")]
    pub fn system_identity_key(mut self, key: SystemIdentityKey) -> Self {
        self.system_identity_key = Some(key);
        self
    }

    /// Stores recordings in `sink` and enables host `start_recording` /
    /// `stop_recording` requests. Without a sink, recording requests are
    /// answered with 501 and [`SeaMeetServer::start_recording`] returns
    /// [`RecordingError::NoSink`].
    #[cfg(feature = "recording")]
    pub fn recording_sink<S: RecordingSink>(mut self, sink: S) -> Self {
        self.recorder = Some(Box::new(move |deps| recording::spawn(sink, deps)));
        self
    }

    // ── Build ────────────────────────────────────────────────────────

    fn validate(&self) -> Result<(), SeaMeetError> {
        let invalid = |what: &str| Err(SeaMeetError::Config(what.to_owned()));
        if self.event_capacity == 0 || self.event_capacity > usize::MAX / 2 {
            return invalid("event_capacity must be between 1 and usize::MAX / 2");
        }
        if self.max_room_members == Some(0) {
            return invalid("max_room_members must be at least 1");
        }
        if self.max_rooms == Some(0) {
            return invalid("max_rooms must be at least 1");
        }
        if self.max_room_id_len == Some(0) {
            return invalid("max_room_id_len must be at least 1");
        }
        #[cfg(feature = "tungstenite")]
        {
            if self.max_connections == 0 {
                return invalid("max_connections must be at least 1");
            }
            if self.max_connections_per_ip == Some(0) {
                return invalid(
                    "max_connections_per_ip must be at least 1; pass None to remove the cap",
                );
            }
            if self.max_message_size == 0 {
                return invalid("max_message_size must be at least 1");
            }
        }
        if self.auth_timeout.is_zero() {
            return invalid("auth_timeout must not be zero");
        }
        if self.rate_check_timeout.is_zero() {
            return invalid("rate_check_timeout must not be zero");
        }
        if self.rate_limit.is_some_and(|limit| limit.burst == 0) {
            return invalid("rate_limit burst must be at least 1; pass None to disable the limit");
        }
        if !self.advertises_an_address() {
            return invalid(
                "no reachable ICE address: set host_ip or public_ip, bind udp_bind_ip to a \
                 specific address, or call local_only() for local development",
            );
        }
        Ok(())
    }

    fn advertises_an_address(&self) -> bool {
        self.local_only
            || self.host_ip.is_some()
            || self.public_ip.is_some()
            || self.udp_bind_ip.is_some_and(|ip| !ip.is_unspecified())
    }

    /// Fails with [`SeaMeetError::Config`] when a setting cannot work, such
    /// as a zero capacity or limit, or when no address a remote client can
    /// reach is configured (see [`Self::local_only`]).
    pub async fn build(self) -> Result<SeaMeetServer, SeaMeetError> {
        self.validate()?;
        if self.auth_fn.is_none() && !self.allow_unauth_joins {
            return Err(SeaMeetError::Signaling(
                "no authentication policy configured: call \
                 SeaMeetServerBuilder::on_authenticate(...) or, for local \
                 development only, ::allow_unauthenticated_joins()"
                    .to_owned(),
            ));
        }
        if self.auth_fn.is_none() {
            #[cfg(feature = "tungstenite")]
            let ws_addr = self.ws_addr.as_str();
            #[cfg(not(feature = "tungstenite"))]
            let ws_addr = "";
            tracing::warn!(
                ws_addr = %ws_addr,
                "SeaMeetServer starting WITHOUT authentication \
                 (allow_unauthenticated_joins). Any client can join any room. \
                 Do not use this in production."
            );
        }

        let defaults = SfuConfig::default();
        let sfu_config = SfuConfig {
            udp_port: self.udp_port,
            udp_bind_ip: self.udp_bind_ip.unwrap_or(defaults.udp_bind_ip),
            host_ip: self.host_ip,
            public_ip: self.public_ip,
            bwe_kbps: self.bwe_kbps,
            allow_private_ice_candidates: self.allow_private_ice_candidates,
            udp_recv_buffer_size: self.udp_recv_buffer_size,
            udp_send_buffer_size: self.udp_send_buffer_size,
        };

        #[cfg(feature = "tungstenite")]
        let listener = if self.listener {
            Some(
                WsListener::bind(&self.ws_addr)
                    .await?
                    .with_max_connections(self.max_connections)
                    .with_max_connections_per_ip(self.max_connections_per_ip)
                    .with_max_message_size(self.max_message_size),
            )
        } else {
            None
        };

        let sfu = SfuServer::new(sfu_config).await?;
        #[cfg(feature = "recording")]
        let taps = sfu.taps();
        let state = sfu.signaling_state();
        drop(crate::signaling::engine::spawn_room_status_coalescer(
            &state,
            crate::signaling::engine::ROOM_STATUS_WINDOW,
        ));
        state.write().await.set_max_rooms(self.max_rooms);
        if self.require_e2ee {
            state.write().await.set_e2ee_required(true);
        }
        let udp_port = sfu.udp_local_addr().port();

        let (event_tx, _) = broadcast::channel::<ServerEvent>(self.event_capacity);
        let (message_tx, _) = broadcast::channel::<ServerEvent>(self.event_capacity);
        let (rejection_tx, _) = broadcast::channel::<ServerEvent>(self.event_capacity);

        let hooks = Arc::new(ClosureHooks {
            inner: sfu,
            auth_fn: self.auth_fn,
            rate_fn: self.rate_fn,
            rate_limit: self.rate_limit,
            event_tx: event_tx.clone(),
            message_tx: message_tx.clone(),
            rejection_tx: rejection_tx.clone(),
            max_room_members: self.max_room_members,
            max_chat_history: self.max_chat_history,
            max_room_id_len: self.max_room_id_len,
            max_display_name_len: self.max_display_name_len,
            require_e2ee: self.require_e2ee,
            e2ee_join_timeout: self.e2ee_join_timeout,
            auth_timeout: self.auth_timeout,
            rate_check_timeout: self.rate_check_timeout,
        });

        #[cfg(feature = "system-apps")]
        let system_apps = SystemApps::new(
            Arc::clone(&state),
            self.system_identity_key
                .unwrap_or_else(SystemIdentityKey::generate),
        );

        #[cfg(feature = "recording")]
        let recordings = {
            let deps = RecorderDeps {
                state: Arc::clone(&state),
                apps: system_apps.clone(),
                taps,
                events: event_tx.clone(),
            };
            self.recorder
                .map_or_else(Recordings::disabled, |factory| factory(deps))
        };

        let shutdown = ShutdownHandle::new();
        let room_control = RoomControl {
            state: Arc::clone(&state),
        };
        let handler = ConnectionHandler {
            hooks,
            state,
            shutdown: shutdown.clone(),
        };

        Ok(SeaMeetServer {
            #[cfg(feature = "tungstenite")]
            listener,
            handler,
            connection_fn: self.connection_fn,
            shutdown,
            shutdown_grace: self.shutdown_grace,
            #[cfg(feature = "recording")]
            recording_shutdown_grace: self.recording_shutdown_grace,
            event_tx,
            message_tx,
            rejection_tx,
            udp_port,
            room_control,
            #[cfg(feature = "system-apps")]
            system_apps,
            #[cfg(feature = "recording")]
            recordings,
        })
    }
}

/// A running SFU with its signaling and media endpoints.
pub struct SeaMeetServer {
    #[cfg(feature = "tungstenite")]
    listener: Option<WsListener>,
    handler: ConnectionHandler,
    connection_fn: Option<ConnectionFn>,
    shutdown: ShutdownHandle,
    shutdown_grace: std::time::Duration,
    #[cfg(feature = "recording")]
    recording_shutdown_grace: std::time::Duration,
    event_tx: broadcast::Sender<ServerEvent>,
    message_tx: broadcast::Sender<ServerEvent>,
    rejection_tx: broadcast::Sender<ServerEvent>,
    udp_port: u16,
    room_control: RoomControl,
    #[cfg(feature = "system-apps")]
    system_apps: SystemApps,
    #[cfg(feature = "recording")]
    recordings: Recordings,
}

impl SeaMeetServer {
    /// Starts a [`SeaMeetServerBuilder`] with default settings.
    pub fn builder() -> SeaMeetServerBuilder {
        SeaMeetServerBuilder::new()
    }

    /// Subscribe to server events. Multiple receivers are supported.
    ///
    /// A receiver that falls more than `event_capacity` events behind loses
    /// the oldest ones. [`ServerEvent::MessageReceived`] is not sent here:
    /// see [`Self::message_events`]; neither are [`ServerEvent::AuthRejected`]
    /// and [`ServerEvent::RateLimited`]: see [`Self::rejection_events`].
    pub fn events(&self) -> broadcast::Receiver<ServerEvent> {
        self.event_tx.subscribe()
    }

    /// Subscribe to [`ServerEvent::MessageReceived`], one event per client
    /// message. It has its own queue so that message traffic cannot push
    /// lifecycle events out of [`Self::events`].
    pub fn message_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.message_tx.subscribe()
    }

    /// Subscribe to [`ServerEvent::AuthRejected`] and
    /// [`ServerEvent::RateLimited`]. Their rate is chosen by clients,
    /// authenticated or not, so they have their own queue and cannot push
    /// lifecycle and recording events out of [`Self::events`].
    pub fn rejection_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.rejection_tx.subscribe()
    }

    /// A cloneable handle to [`Self::stats`] that stays usable after [`Self::run`].
    pub fn stats_handle(&self) -> StatsHandle {
        StatsHandle {
            hooks: Arc::clone(&self.handler.hooks),
            state: Arc::clone(&self.handler.state),
        }
    }

    /// A snapshot of the server counters and room occupancy.
    pub async fn stats(&self) -> ServerStats {
        self.stats_handle().stats().await
    }

    /// The address the WebSocket listener is bound to, or `None` when built
    /// with `without_listener()`.
    pub fn ws_local_addr(&self) -> Option<std::net::SocketAddr> {
        #[cfg(feature = "tungstenite")]
        {
            self.listener.as_ref().and_then(|l| l.local_addr().ok())
        }
        #[cfg(not(feature = "tungstenite"))]
        {
            None
        }
    }

    /// The UDP media port the server is bound to.
    pub fn udp_port(&self) -> u16 {
        self.udp_port
    }

    /// A handle for feeding connections accepted by the host into the SFU flow.
    pub fn connection_handler(&self) -> ConnectionHandler {
        self.handler.clone()
    }

    /// A handle to inspect and moderate rooms.
    pub fn room_control(&self) -> RoomControl {
        self.room_control.clone()
    }

    /// Snapshots all open rooms.
    pub async fn rooms(&self) -> Vec<RoomInfo> {
        self.room_control.rooms().await
    }

    /// Asks a participant to disconnect from a room; `false` if it is not connected there.
    pub async fn kick(&self, room_id: &str, participant: ParticipantId) -> bool {
        self.room_control.kick(room_id, participant).await
    }

    /// Disconnects every participant of a room and returns how many were told to leave.
    pub async fn close_room(&self, room_id: &str) -> usize {
        self.room_control.close_room(room_id).await
    }

    /// A handle that attaches system apps to rooms. It stays usable after
    /// [`Self::run`] has consumed the server.
    #[cfg(feature = "system-apps")]
    pub fn system_apps(&self) -> SystemApps {
        self.system_apps.clone()
    }

    /// The fingerprint participants compare to trust attached apps.
    #[cfg(feature = "system-apps")]
    pub fn system_identity_fingerprint(&self) -> Fingerprint {
        self.system_apps.fingerprint()
    }

    /// A handle that starts and stops recordings. It stays usable after
    /// [`Self::run`] has consumed the server. Without a recording sink every
    /// call returns [`RecordingError::NoSink`].
    #[cfg(feature = "recording")]
    pub fn recordings(&self) -> Recordings {
        self.recordings.clone()
    }

    /// Starts recording `room_id`. See [`Recordings::start`].
    #[cfg(feature = "recording")]
    pub async fn start_recording(&self, room_id: &str) -> Result<RecordingId, RecordingError> {
        self.recordings.start(room_id).await
    }

    /// Stops recording `room_id`. See [`Recordings::stop`].
    #[cfg(feature = "recording")]
    pub async fn stop_recording(&self, room_id: &str) -> Result<RecordingId, RecordingError> {
        self.recordings.stop(room_id).await
    }

    /// Finalises the recording whose manifest is at `manifest_key`. See
    /// [`Recordings::finalize`].
    #[cfg(feature = "recording")]
    pub async fn finalize_recording(&self, manifest_key: &str) -> Result<Manifest, RecordingError> {
        self.recordings.finalize(manifest_key).await
    }

    /// A handle that stops [`Self::run`] / [`Self::run_until`].
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Run the accept loop until [`ShutdownHandle::shutdown`] is called.
    /// See [`Self::run_until`] for the error.
    pub async fn run(self) -> Result<(), SeaMeetError> {
        self.run_until(std::future::pending()).await
    }

    /// Run the accept loop until `signal` completes or shutdown is requested.
    /// On exit the listener is dropped and two things happen at once: every
    /// connection is closed with an error and aborted if it is still open
    /// after the shutdown grace period, and recordings are stopped and
    /// finalised within the recording shutdown grace period. Then the SFU
    /// media tasks and the UDP reader are stopped.
    ///
    /// Recordings that an earlier process left unfinished in the sink are
    /// finalised in the background once the loop starts.
    ///
    /// The server also stops, in the same way, when the task that reads the
    /// UDP media socket ends on its own: no room has media without it. The
    /// call then returns [`SeaMeetError::Media`].
    #[cfg_attr(not(feature = "tungstenite"), allow(unused_mut))]
    pub async fn run_until<F: Future<Output = ()>>(
        mut self,
        signal: F,
    ) -> Result<(), SeaMeetError> {
        #[cfg(feature = "recording")]
        self.recordings.recover_at_startup();
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut media_down = false;
        tokio::pin!(signal);
        loop {
            while let Some(ended) = tasks.try_join_next() {
                log_panic(ended);
            }
            #[cfg(feature = "tungstenite")]
            let accepted = async {
                match self.listener.as_mut() {
                    Some(listener) => listener.accept().await,
                    None => std::future::pending().await,
                }
            };
            #[cfg(not(feature = "tungstenite"))]
            let accepted = std::future::pending::<Option<IncomingConnection>>();
            tokio::select! {
                _ = &mut signal => break,
                _ = self.shutdown.wait() => break,
                _ = self.handler.hooks.inner.reader_stopped() => {
                    media_down = true;
                    break;
                }
                conn = accepted => match conn {
                    Some(conn) => {
                        let handler = self.handler.clone();
                        match &self.connection_fn {
                            Some(f) => {
                                tasks.spawn(f(conn, handler));
                            }
                            None => {
                                tasks.spawn(async move { handler.handle(conn).await });
                            }
                        }
                    }
                    None => break,
                },
            }
        }
        #[cfg(feature = "tungstenite")]
        {
            self.listener = None;
        }
        self.shutdown.shutdown();
        let grace = self.shutdown_grace;
        let connections = async {
            let drained = async {
                while let Some(ended) = tasks.join_next().await {
                    log_panic(ended);
                }
            };
            if tokio::time::timeout(grace, drained).await.is_err() {
                tracing::warn!(
                    ?grace,
                    "shutdown grace period elapsed, aborting connections"
                );
            }
            tasks.abort_all();
        };
        #[cfg(feature = "recording")]
        {
            let grace = self.recording_shutdown_grace;
            let recordings = async {
                if tokio::time::timeout(grace, self.recordings.shutdown())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        ?grace,
                        "recording shutdown grace period elapsed, recordings left unfinalised"
                    );
                }
            };
            tokio::join!(recordings, connections);
        }
        #[cfg(not(feature = "recording"))]
        connections.await;
        self.handler.hooks.inner.shutdown();
        if media_down {
            return Err(SeaMeetError::Media(
                "the UDP reader task ended, the server was stopped".to_owned(),
            ));
        }
        Ok(())
    }
}

fn log_panic(ended: Result<(), tokio::task::JoinError>) {
    if let Err(e) = ended {
        if e.is_panic() {
            tracing::error!(error = %e, "connection task panicked");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::Role;
    use crate::signaling::transport::{ConnectionReader, WsSink};
    use crate::signaling::SdpMessage;
    use std::time::Duration;
    use tokio::sync::mpsc;

    struct MockReader {
        rx: mpsc::UnboundedReceiver<String>,
    }

    impl ConnectionReader for MockReader {
        fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async { self.rx.recv().await })
        }
    }

    pub(crate) fn mock_connection() -> (
        IncomingConnection,
        mpsc::UnboundedSender<String>,
        mpsc::Receiver<String>,
    ) {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (writer, out_rx) = WsSink::channel(64);
        let conn = IncomingConnection {
            reader: Box::new(MockReader { rx: in_rx }),
            writer,
            writer_handle: None,
            context: ConnectionContext::new(),
        };
        (conn, in_tx, out_rx)
    }

    async fn join_and_expect_ready(
        in_tx: &mpsc::UnboundedSender<String>,
        out_rx: &mut mpsc::Receiver<String>,
    ) {
        let join = SdpMessage::Join {
            participant: ParticipantId::new(uuid::Uuid::from_u128(1)),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        in_tx.send(serde_json::to_string(&join).unwrap()).unwrap();
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("timed out waiting for ready")
                .expect("sink closed");
            if let Ok(SdpMessage::Ready { .. }) = serde_json::from_str(&raw) {
                return;
            }
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn builder_rate_limit_applies_to_connections() {
        let server = SeaMeetServer::builder()
            .ws_addr("127.0.0.1:0")
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .rate_limit(Some(RateLimit::new(2, 1)))
            .build()
            .await
            .unwrap();
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        tokio::spawn(async move { handler.handle(conn).await });
        join_and_expect_ready(&in_tx, &mut out_rx).await;
        for _ in 0..5 {
            in_tx.send("not json".to_owned()).unwrap();
        }
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("timeout")
                .expect("closed");
            if let Ok(SdpMessage::Error { code, .. }) = serde_json::from_str(&raw) {
                assert_eq!(code, 429);
                return;
            }
        }
    }

    fn unbound() -> SeaMeetServerBuilder {
        SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
    }

    #[tokio::test]
    async fn build_refuses_a_server_only_reachable_on_loopback() {
        let base = || {
            SeaMeetServer::builder()
                .without_listener()
                .udp_port(0)
                .allow_unauthenticated_joins()
        };
        let error = base().build().await.err();
        assert!(
            matches!(&error, Some(SeaMeetError::Config(m)) if m.contains("local_only")),
            "{error:?}"
        );
        let lan = IpAddr::from([192, 168, 1, 10]);
        let reachable = [
            base().local_only(),
            base().host_ip(lan),
            base().public_ip(IpAddr::from([203, 0, 113, 7])),
            base().udp_bind_ip(IpAddr::from([127, 0, 0, 1])),
        ];
        for builder in reachable {
            assert!(builder.build().await.is_ok());
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn build_rejects_settings_that_cannot_work() {
        let rejected = [
            unbound().event_capacity(0),
            unbound().event_capacity(usize::MAX),
            unbound().max_room_members(0),
            unbound().max_rooms(0),
            unbound().max_room_id_len(0),
            unbound().max_connections(0),
            unbound().max_message_size(0),
            unbound().max_connections_per_ip(Some(0)),
            unbound().auth_timeout(Duration::ZERO),
            unbound().rate_check_timeout(Duration::ZERO),
            unbound().rate_limit(Some(RateLimit::new(0, 10))),
        ];
        for builder in rejected {
            assert!(matches!(
                builder.build().await,
                Err(SeaMeetError::Config(_))
            ));
        }
        assert!(unbound()
            .max_chat_history(0)
            .rate_limit(None)
            .build()
            .await
            .is_ok());
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_shutdown_releases_ports() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = probe.local_addr().unwrap();
        drop(probe);
        let server = SeaMeetServer::builder()
            .ws_addr(ws_addr.to_string())
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let udp_port = server.udp_port();
        let handle = server.shutdown_handle();
        let run = tokio::spawn(server.run());
        tokio::time::sleep(Duration::from_millis(50)).await;

        handle.shutdown();
        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("run_until did not return")
            .unwrap()
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let tcp = tokio::net::TcpListener::bind(ws_addr).await;
            let udp = tokio::net::UdpSocket::bind(("0.0.0.0", udp_port)).await;
            if tcp.is_ok() && udp.is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "ports not released: tcp={:?} udp={:?}",
                tcp.err(),
                udp.err()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_run_until_stops_on_signal() {
        let server = SeaMeetServer::builder()
            .ws_addr("127.0.0.1:0")
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            server.run_until(std::future::ready(())),
        )
        .await
        .expect("run_until did not return")
        .unwrap();
    }

    #[tokio::test]
    async fn stats_handle_taken_before_run_reads_a_running_server() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let handle = server.stats_handle();
        let shutdown = server.shutdown_handle();
        let run = tokio::spawn(server.run());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!run.is_finished());

        assert_eq!(handle.stats().await, ServerStats::default());

        shutdown.shutdown();
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run did not return")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn test_stats_follow_rooms_and_participants() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        assert_eq!(server.stats().await, ServerStats::default());

        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        tokio::spawn(async move { handler.handle(conn).await });
        join_and_expect_ready(&in_tx, &mut out_rx).await;

        let stats = server.stats().await;
        assert_eq!((stats.rooms, stats.participants), (1, 1));
        assert_eq!(stats.packets_received, 0);
        server.shutdown_handle().shutdown();
    }

    async fn first_join_reply(server: &SeaMeetServer, claimed: u128) -> SdpMessage {
        join_reply_with(server, claimed, ConnectionContext::new()).await
    }

    async fn join_reply_with(
        server: &SeaMeetServer,
        claimed: u128,
        context: ConnectionContext,
    ) -> SdpMessage {
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        let conn = conn.with_context(context);
        tokio::spawn(async move { handler.handle(conn).await });
        let join = SdpMessage::Join {
            participant: ParticipantId::new(uuid::Uuid::from_u128(claimed)),
            room_id: "r".into(),
            display_name: None,
            token: Some("t".into()),
            protocol: None,
        };
        in_tx.send(serde_json::to_string(&join).unwrap()).unwrap();
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("timed out")
                .expect("sink closed");
            match serde_json::from_str(&raw) {
                Ok(msg @ (SdpMessage::Ready { .. } | SdpMessage::Error { .. })) => return msg,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn test_join_must_use_the_identity_the_token_proves() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .on_authenticate(|_req| async {
                Ok(Admission::identified(ParticipantId::new(
                    uuid::Uuid::from_u128(7),
                )))
            })
            .build()
            .await
            .unwrap();

        assert!(matches!(
            first_join_reply(&server, 7).await,
            SdpMessage::Ready { .. }
        ));
        assert!(matches!(
            first_join_reply(&server, 8).await,
            SdpMessage::Error { code: 401, .. }
        ));
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn test_pre_admitted_connection_skips_the_hook() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&called);
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .on_authenticate(move |_req| {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Err("refused".to_owned()) }
            })
            .build()
            .await
            .unwrap();
        let pid = ParticipantId::new(uuid::Uuid::from_u128(7));
        let context = ConnectionContext::new().with_admission(Admission::identified(pid));

        assert!(matches!(
            join_reply_with(&server, 7, context).await,
            SdpMessage::Ready { .. }
        ));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn test_pre_admitted_connection_must_use_its_identity() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .on_authenticate(|_req| async { Err("refused".to_owned()) })
            .build()
            .await
            .unwrap();
        let pid = ParticipantId::new(uuid::Uuid::from_u128(7));
        let context = ConnectionContext::new().with_admission(Admission::identified(pid));

        assert!(matches!(
            join_reply_with(&server, 8, context).await,
            SdpMessage::Error { code: 401, .. }
        ));
        server.shutdown_handle().shutdown();
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_hook_sees_the_remote_address_of_the_listener() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let (addr_tx, mut addr_rx) = mpsc::unbounded_channel();
        let server = SeaMeetServer::builder()
            .ws_addr("127.0.0.1:0")
            .udp_port(0)
            .local_only()
            .on_authenticate(move |req| {
                let _ = addr_tx.send(req.remote_addr);
                async { Ok(Admission::anonymous()) }
            })
            .build()
            .await
            .unwrap();
        let addr = server.ws_local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let run = tokio::spawn(server.run());

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let client_port = match ws.get_ref() {
            tokio_tungstenite::MaybeTlsStream::Plain(tcp) => tcp.local_addr().unwrap().port(),
            _ => unreachable!(),
        };
        let join = SdpMessage::Join {
            participant: ParticipantId::new(uuid::Uuid::from_u128(1)),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        ws.send(Message::Text(serde_json::to_string(&join).unwrap()))
            .await
            .unwrap();
        let _ = ws.next().await;

        let remote = tokio::time::timeout(Duration::from_secs(2), addr_rx.recv())
            .await
            .expect("hook not called")
            .unwrap()
            .expect("no remote address");
        assert!(remote.ip().is_loopback());
        assert_eq!(remote.port(), client_port);
        shutdown.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(2), run).await;
    }

    #[tokio::test]
    async fn test_auth_hook_is_bounded_and_reported() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .auth_timeout(Duration::from_millis(100))
            .on_authenticate(|_req| std::future::pending())
            .build()
            .await
            .unwrap();
        let mut events = server.rejection_events();

        assert!(matches!(
            first_join_reply(&server, 7).await,
            SdpMessage::Error { code: 401, ref message } if message == "unauthorized"
        ));
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("no event")
            .unwrap();
        assert!(matches!(event, ServerEvent::AuthRejected { .. }));
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn test_rate_check_hook_is_bounded_and_reported() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .rate_check_timeout(Duration::from_millis(50))
            .on_rate_check(|_pid| std::future::pending())
            .build()
            .await
            .unwrap();
        let mut events = server.rejection_events();
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        tokio::spawn(async move { handler.handle(conn).await });
        join_and_expect_ready(&in_tx, &mut out_rx).await;

        let mute = SdpMessage::MuteAudio {
            from: ParticipantId::new(uuid::Uuid::from_u128(1)),
            room_id: "r".into(),
        };
        in_tx.send(serde_json::to_string(&mute).unwrap()).unwrap();

        assert_eq!(next_error(&mut out_rx).await, 429);
        let limited = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(ServerEvent::RateLimited { .. }) = events.recv().await {
                    return;
                }
            }
        })
        .await;
        assert!(limited.is_ok());
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn test_host_admission_from_closure_is_accepted() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .on_authenticate(|_req| async {
                Ok(
                    Admission::identified(ParticipantId::new(uuid::Uuid::from_u128(7)))
                        .with_role(Role::Host),
                )
            })
            .build()
            .await
            .unwrap();

        assert!(matches!(
            first_join_reply(&server, 7).await,
            SdpMessage::Ready { .. }
        ));
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn test_host_accepted_connection_gets_ready() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        let task = tokio::spawn(async move { handler.handle(conn).await });

        join_and_expect_ready(&in_tx, &mut out_rx).await;

        server.shutdown_handle().shutdown();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("handle did not return after shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn test_handle_after_shutdown_returns_immediately() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let handler = server.connection_handler();
        server.shutdown_handle().shutdown();
        let (conn, _in_tx, _out_rx) = mock_connection();
        tokio::time::timeout(Duration::from_secs(1), handler.handle(conn))
            .await
            .expect("handle ran after shutdown");
    }

    #[tokio::test]
    async fn test_shutdown_closes_connections_with_an_error_and_disconnects() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let mut events = server.events();
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        let task = tokio::spawn(async move { handler.handle(conn).await });
        join_and_expect_ready(&in_tx, &mut out_rx).await;

        tokio::time::timeout(
            Duration::from_secs(2),
            server.run_until(std::future::ready(())),
        )
        .await
        .expect("run_until did not return")
        .unwrap();

        let mut closed_with = None;
        while let Some(raw) = out_rx.recv().await {
            if let Ok(SdpMessage::Error { code, message }) = serde_json::from_str(&raw) {
                closed_with = Some((code, message));
            }
        }
        assert_eq!(
            closed_with,
            Some((503, crate::signaling::engine::SERVER_SHUTDOWN.to_owned()))
        );
        task.await.unwrap();
        let disconnected = std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, ServerEvent::PeerDisconnected { .. }));
        assert!(disconnected);
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_shutdown_aborts_connections_after_the_grace_period() {
        let server = SeaMeetServer::builder()
            .ws_addr("127.0.0.1:0")
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .shutdown_grace(Duration::from_millis(100))
            .on_connection(|_conn, _handler| std::future::pending())
            .build()
            .await
            .unwrap();
        let addr = server.ws_local_addr().unwrap();
        let shutdown = server.shutdown_handle();
        let run = tokio::spawn(server.run());
        let _ws = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        shutdown.shutdown();
        tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("run did not return")
            .unwrap()
            .unwrap();
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_on_connection_delegates_to_handler() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = probe.local_addr().unwrap();
        drop(probe);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let server = SeaMeetServer::builder()
            .ws_addr(ws_addr.to_string())
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .on_connection(move |conn, handler| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { handler.handle(conn).await }
            })
            .build()
            .await
            .unwrap();
        let shutdown = server.shutdown_handle();
        let run = tokio::spawn(server.run());

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{ws_addr}"))
            .await
            .unwrap();
        let join = SdpMessage::Join {
            participant: ParticipantId::new(uuid::Uuid::from_u128(1)),
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        ws.send(Message::Text(serde_json::to_string(&join).unwrap()))
            .await
            .unwrap();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("timed out waiting for ready")
                .expect("closed")
                .unwrap();
            if let Message::Text(t) = msg {
                if let Ok(SdpMessage::Ready { .. }) = serde_json::from_str(&t) {
                    break;
                }
            }
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        shutdown.shutdown();
        tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("run did not return")
            .unwrap()
            .unwrap();
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn kicked_websocket_client_gets_the_reason_and_a_close_frame() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let server = SeaMeetServer::builder()
            .ws_addr("127.0.0.1:0")
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let addr = server.ws_local_addr().unwrap();
        let control = server.room_control();
        let shutdown = server.shutdown_handle();
        let run = tokio::spawn(server.run());

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let pid = ParticipantId::new(uuid::Uuid::from_u128(1));
        let join = SdpMessage::Join {
            participant: pid,
            room_id: "r".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        ws.send(Message::Text(serde_json::to_string(&join).unwrap()))
            .await
            .unwrap();
        type Ws = tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >;
        async fn next(ws: &mut Ws) -> Message {
            tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("timed out")
                .expect("closed without a close frame")
                .unwrap()
        }
        loop {
            if let Message::Text(t) = next(&mut ws).await {
                if let Ok(SdpMessage::Ready { .. }) = serde_json::from_str(&t) {
                    break;
                }
            }
        }

        assert!(control.kick("r", pid).await);

        let mut last_error = None;
        let frame = loop {
            match next(&mut ws).await {
                Message::Text(t) => {
                    if let Ok(SdpMessage::Error { code, message }) = serde_json::from_str(&t) {
                        last_error = Some((code, message));
                    }
                }
                Message::Close(frame) => break frame.expect("close frame without a reason"),
                _ => {}
            }
        };
        assert_eq!(last_error, Some((403, "kicked".to_owned())));
        assert_eq!(u16::from(frame.code), 4403);
        assert_eq!(frame.reason, "kicked");

        shutdown.shutdown();
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run did not return")
            .unwrap()
            .unwrap();
    }

    #[cfg(feature = "recording")]
    mod slow_sink {
        use crate::recording::{FsSink, ObjectKey, RecordingSink, SinkError};
        use bytes::Bytes;
        use std::time::Duration;

        pub(super) struct SlowSink {
            pub(super) inner: FsSink,
        }

        impl RecordingSink for SlowSink {
            type Writer = <FsSink as RecordingSink>::Writer;

            async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
                tokio::time::sleep(Duration::from_millis(300)).await;
                self.inner.put(key, body).await
            }

            async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
                self.inner.get(key).await
            }

            async fn create(&self, key: &ObjectKey) -> Result<Self::Writer, SinkError> {
                self.inner.create(key).await
            }

            async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
                self.inner.list_prefixes().await
            }

            async fn list(&self, prefix: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
                self.inner.list(prefix).await
            }

            async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
                self.inner.delete(key).await
            }

            async fn delete_prefix(&self, prefix: &ObjectKey) -> Result<(), SinkError> {
                self.inner.delete_prefix(prefix).await
            }
        }
    }

    #[cfg(feature = "recording")]
    async fn stored_status_after_shutdown(recording_grace: Duration) -> String {
        let dir = tempfile::TempDir::new().unwrap();
        let sink = slow_sink::SlowSink {
            inner: recording::FsSink::new(dir.path().to_owned()),
        };
        let server = unbound()
            .shutdown_grace(Duration::from_millis(50))
            .recording_shutdown_grace(recording_grace)
            .recording_sink(sink)
            .build()
            .await
            .unwrap();
        let _peer = join_room(&server, 1);
        wait_for_ids(&server, "r", &[1]).await;
        let id = server.start_recording("r").await.unwrap();
        let stored = dir.path().join(format!("{id}/manifest.json"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !stored.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("first manifest stored");

        tokio::time::timeout(
            Duration::from_secs(10),
            server.run_until(std::future::ready(())),
        )
        .await
        .expect("run_until did not return")
        .unwrap();

        let raw = std::fs::read(stored).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        manifest["status"].as_str().unwrap().to_owned()
    }

    #[cfg(feature = "recording")]
    #[tokio::test]
    async fn recordings_finalise_past_the_connection_grace() {
        assert_eq!(
            stored_status_after_shutdown(Duration::from_secs(8)).await,
            "complete"
        );
    }

    #[cfg(feature = "recording")]
    #[tokio::test]
    async fn recording_grace_bounds_finalisation() {
        assert_eq!(
            stored_status_after_shutdown(Duration::from_millis(100)).await,
            "recording"
        );
    }

    #[tokio::test]
    async fn dead_udp_reader_stops_the_server_with_an_error() {
        let server = unbound().build().await.unwrap();
        let shutdown = server.shutdown_handle();
        let mut peer = join_room(&server, 1);
        wait_for_ids(&server, "r", &[1]).await;
        let sfu = Arc::clone(&server.handler.hooks.inner);
        let run = tokio::spawn(server.run());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!run.is_finished());

        sfu.report_reader_stopped();

        let stopped = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run did not return")
            .unwrap();
        assert!(matches!(stopped, Err(SeaMeetError::Media(_))));
        assert!(shutdown.is_shutdown());
        assert_eq!(next_error(&mut peer).await, 503);
    }

    fn lifecycle(events: &mut broadcast::Receiver<ServerEvent>) -> Vec<String> {
        std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event {
                ServerEvent::RoomCreated { room_id } => format!("created {room_id}"),
                ServerEvent::RoomDestroyed { room_id } => format!("destroyed {room_id}"),
                ServerEvent::PeerConnected { participant, .. } => {
                    format!("connected {}", participant.as_uuid().as_u128())
                }
                ServerEvent::PeerDisconnected { participant, .. } => {
                    format!("disconnected {}", participant.as_uuid().as_u128())
                }
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn refused_join_emits_no_lifecycle_event() {
        let server = unbound().max_room_members(1).build().await.unwrap();
        let mut events = server.events();
        let _first = join_room(&server, 1);
        wait_for_ids(&server, "r", &[1]).await;

        let mut refused = join_room(&server, 2);
        assert_eq!(next_error(&mut refused).await, 403);
        drop(refused);
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(lifecycle(&mut events), ["created r", "connected 1"]);
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn simultaneous_first_joins_create_the_room_once() {
        let server = unbound().build().await.unwrap();
        let mut events = server.events();
        let _peers: Vec<_> = (1..=8).map(|id| join_room(&server, id)).collect();
        wait_for_ids(&server, "r", &[1, 2, 3, 4, 5, 6, 7, 8]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let seen = lifecycle(&mut events);
        assert_eq!(seen.iter().filter(|e| *e == "created r").count(), 1);
        assert_eq!(seen[0], "created r");
        assert_eq!(seen.len(), 9);
        server.shutdown_handle().shutdown();
    }

    #[tokio::test]
    async fn message_events_have_their_own_queue() {
        let server = unbound().build().await.unwrap();
        let mut events = server.events();
        let mut messages = server.message_events();
        let handler = server.connection_handler();
        let (conn, in_tx, mut out_rx) = mock_connection();
        tokio::spawn(async move { handler.handle(conn).await });
        join_and_expect_ready(&in_tx, &mut out_rx).await;

        let received = tokio::time::timeout(Duration::from_secs(1), messages.recv())
            .await
            .expect("no message event")
            .unwrap();
        assert!(matches!(
            received,
            ServerEvent::MessageReceived { ref message_type, .. } if message_type == "join"
        ));
        assert_eq!(lifecycle(&mut events), ["created r", "connected 1"]);
        server.shutdown_handle().shutdown();
    }

    fn join_room(server: &SeaMeetServer, id: u128) -> mpsc::Receiver<String> {
        let handler = server.connection_handler();
        let (conn, in_tx, out_rx) = mock_connection();
        tokio::spawn(async move {
            let join = SdpMessage::Join {
                participant: ParticipantId::new(uuid::Uuid::from_u128(id)),
                room_id: "r".into(),
                display_name: None,
                token: None,
                protocol: None,
            };
            in_tx.send(serde_json::to_string(&join).unwrap()).unwrap();
            handler.handle(conn).await
        });
        out_rx
    }

    async fn next_error(out_rx: &mut mpsc::Receiver<String>) -> u16 {
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("timeout")
                .expect("closed");
            if let Ok(SdpMessage::Error { code, .. }) = serde_json::from_str(&raw) {
                return code;
            }
        }
    }

    async fn drained(out_rx: &mut mpsc::Receiver<String>) -> bool {
        tokio::time::timeout(Duration::from_secs(2), async {
            while out_rx.recv().await.is_some() {}
        })
        .await
        .is_ok()
    }

    async fn ids_in(server: &SeaMeetServer, room: &str) -> Vec<u128> {
        let mut ids: Vec<u128> = server
            .rooms()
            .await
            .into_iter()
            .filter(|r| r.id == room)
            .flat_map(|r| r.participants)
            .map(|p| p.id.as_uuid().as_u128())
            .collect();
        ids.sort_unstable();
        ids
    }

    async fn wait_for_ids(server: &SeaMeetServer, room: &str, want: &[u128]) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while ids_in(server, room).await != want {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("room membership");
    }

    #[tokio::test]
    async fn host_lists_kicks_and_closes_rooms() {
        let server = SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let mut first = join_room(&server, 1);
        let mut second = join_room(&server, 2);
        wait_for_ids(&server, "r", &[1, 2]).await;

        let control = server.room_control();
        assert!(
            control
                .kick("r", ParticipantId::new(uuid::Uuid::from_u128(1)))
                .await
        );
        assert_eq!(next_error(&mut first).await, 403);
        assert!(drained(&mut first).await);
        wait_for_ids(&server, "r", &[2]).await;
        assert!(
            !server
                .kick("other", ParticipantId::new(uuid::Uuid::from_u128(2)))
                .await
        );

        assert_eq!(server.close_room("r").await, 1);
        assert_eq!(next_error(&mut second).await, 410);
        assert!(drained(&mut second).await);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !server.rooms().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("room closed");
        server.shutdown_handle().shutdown();
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_failed_ws_bind_releases_udp_port() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = taken.local_addr().unwrap();
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_addr = probe.local_addr().unwrap();
        drop(probe);

        let result = SeaMeetServer::builder()
            .ws_addr(ws_addr.to_string())
            .udp_bind_ip(udp_addr.ip())
            .udp_port(udp_addr.port())
            .allow_unauthenticated_joins()
            .build()
            .await;
        assert!(result.is_err());

        tokio::task::yield_now().await;
        std::net::UdpSocket::bind(udp_addr).expect("udp port still bound");
    }
}
