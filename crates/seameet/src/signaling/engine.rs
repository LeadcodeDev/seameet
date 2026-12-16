use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::domain::{Admission, ParticipantId, Role};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::{oneshot, RwLock};
use tokio::time::{Instant, Sleep};
use tracing::{info, warn};

#[cfg(feature = "system-apps")]
use crate::signaling::apps::AppMember;
use crate::signaling::apps::{AppSignal, KeyAnnouncement};
#[cfg(not(feature = "system-apps"))]
use crate::signaling::message::AppStatus;
use crate::signaling::message::{ParticipantStatus, SdpMessage};
use crate::signaling::recording::{RecordingAction, RecordingRequest, RoomRecordingState};
#[cfg(test)]
use crate::signaling::transport::OUTBOUND_QUEUE_CAP;
use crate::signaling::transport::{Close, ConnectionContext, IncomingConnection};
use serde::{Deserialize, Serialize};

pub use crate::signaling::transport::WsSink;

/// How long a connection may stay open without an admitted join.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the writer of a transport without graceful close is given to
/// put a final error on the wire before it is aborted.
const CLOSE_FLUSH_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// How long a transport may take to carry out a close request.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// WebSocket close code for a join the server refused.
const CLOSE_POLICY_VIOLATION: u16 = 1008;

/// Offset of the application close codes: `4000 + status`.
const CLOSE_CODE_BASE: u16 = 4000;

/// Messages a connection may send before its join is admitted.
const MAX_MESSAGES_BEFORE_JOIN: u32 = 8;

/// Maximum size in bytes of a chat message's content, once escaped as a
/// JSON string.
pub const MAX_CHAT_CONTENT_BYTES: usize = 8 * 1024;

const TOO_MANY_ROOMS: &str = "too many rooms";

/// Signaling protocol version this server speaks, sent in `ready`. A `join`
/// that names another version is refused with error 426.
pub const PROTOCOL_VERSION: u32 = 1;

fn supports_protocol(version: u32) -> bool {
    version == PROTOCOL_VERSION
}

fn json_escaped_len(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

// ── Domain types ────────────────────────────────────────────────────────

/// Tracks the media state (audio/video/screenshare) for a participant.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemberMediaState {
    pub audio_muted: bool,
    pub video_muted: bool,
    pub screen_sharing: bool,
    pub e2ee: bool,
}

/// A connected participant within the signaling system.
#[derive(Debug, Clone)]
pub struct Member {
    /// The participant's unique identifier.
    pub id: ParticipantId,
    /// Outbound channel to send messages to this member.
    sink: WsSink,
    /// Optional human-readable name.
    pub display_name: Option<String>,
    /// Current media state.
    pub media_state: MemberMediaState,
    /// Role granted by the admission.
    pub role: Role,
    #[cfg(feature = "system-apps")]
    pub(super) announced_key: Option<KeyAnnouncement>,
}

impl Member {
    /// Creates a new member with a display name and an admitted role.
    pub fn new(id: ParticipantId, sink: WsSink, display_name: Option<String>, role: Role) -> Self {
        Self {
            id,
            sink,
            display_name,
            media_state: MemberMediaState::default(),
            role,
            #[cfg(feature = "system-apps")]
            announced_key: None,
        }
    }

    /// Sends a serialized message to this member. Returns `true` on success.
    pub fn send(&self, msg: &str) -> bool {
        self.sink.send(msg.to_owned())
    }
}

/// A named signaling room containing members.
#[derive(Debug)]
pub struct Room {
    pub(super) members: HashMap<ParticipantId, Member>,
    /// Stored raw JSON of chat messages for late joiners.
    chat_history: Vec<String>,
    #[cfg(feature = "system-apps")]
    pub(super) apps: HashMap<ParticipantId, AppMember>,
    pub(super) recording: Option<RoomRecordingState>,
}

impl Room {
    /// Creates an empty room.
    pub fn new() -> Self {
        Self {
            members: HashMap::new(),
            chat_history: Vec::new(),
            #[cfg(feature = "system-apps")]
            apps: HashMap::new(),
            recording: None,
        }
    }

    /// Appends a raw JSON chat message to the room history, dropping the
    /// oldest ones beyond `max_entries`. With `max_entries == 0` nothing is
    /// kept.
    pub fn push_chat(&mut self, raw: &str, max_entries: usize) {
        if max_entries == 0 {
            self.chat_history.clear();
            return;
        }
        if self.chat_history.len() >= max_entries {
            let excess = self.chat_history.len() + 1 - max_entries;
            self.chat_history.drain(..excess);
        }
        self.chat_history.push(raw.to_owned());
    }

    /// Returns the stored chat history.
    pub fn chat_history(&self) -> &[String] {
        &self.chat_history
    }

    /// Returns the number of members in this room.
    #[cfg(test)]
    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    fn is_full_for(&self, joiner: &ParticipantId, cap: usize) -> bool {
        self.members
            .values()
            .filter(|m| m.id != *joiner && !m.sink.is_closed())
            .count()
            >= cap
    }

    /// Adds a member to the room. Returns `true` if this is the first member (initiator).
    pub fn join(&mut self, member: Member) -> bool {
        let is_first = self.members.is_empty();
        self.members.insert(member.id, member);
        is_first
    }

    /// Removes a member from the room. Returns `true` if the room is now empty.
    pub fn leave(&mut self, id: &ParticipantId) -> bool {
        self.members.remove(id);
        self.members.is_empty()
    }

    /// Returns the member with the given id, if present.
    pub fn get(&self, id: &ParticipantId) -> Option<&Member> {
        self.members.get(id)
    }

    /// Sends a message to all members except `exclude`.
    pub fn broadcast(&self, msg: &str, exclude: &ParticipantId) {
        for member in self.members.values() {
            if member.id != *exclude {
                member.send(msg);
            }
        }
    }

    /// Removes members whose WebSocket channel is closed (receiver dropped).
    /// Returns the IDs of pruned members.
    pub fn prune_stale(&mut self) -> Vec<ParticipantId> {
        let stale: Vec<ParticipantId> = self
            .members
            .values()
            .filter(|m| m.sink.is_closed())
            .map(|m| m.id)
            .collect();
        for id in &stale {
            self.members.remove(id);
        }
        stale
    }

    /// Returns the IDs of all members except `exclude`.
    pub fn peer_ids(&self, exclude: &ParticipantId) -> Vec<ParticipantId> {
        self.members
            .keys()
            .filter(|id| *id != exclude)
            .copied()
            .collect()
    }

    /// Returns the sinks of all members except `exclude`.
    pub fn peer_sinks(&self, exclude: &ParticipantId) -> Vec<WsSink> {
        self.members
            .values()
            .filter(|m| m.id != *exclude)
            .map(|m| m.sink.clone())
            .collect()
    }

    /// Sends a message to ALL members (including the sender).
    pub fn broadcast_all(&self, msg: &str) {
        for member in self.members.values() {
            member.send(msg);
        }
    }

    /// Sets audio muted state for a member.
    pub fn set_audio_muted(&mut self, id: &ParticipantId, muted: bool) {
        if let Some(member) = self.members.get_mut(id) {
            member.media_state.audio_muted = muted;
        }
    }

    /// Sets video muted state for a member.
    pub fn set_video_muted(&mut self, id: &ParticipantId, muted: bool) {
        if let Some(member) = self.members.get_mut(id) {
            member.media_state.video_muted = muted;
        }
    }

    /// Sets screen sharing state for a member.
    pub fn set_screen_sharing(&mut self, id: &ParticipantId, sharing: bool) {
        if let Some(member) = self.members.get_mut(id) {
            member.media_state.screen_sharing = sharing;
        }
    }

    /// Sets E2EE active state for a member.
    pub fn set_e2ee(&mut self, id: &ParticipantId, active: bool) {
        if let Some(member) = self.members.get_mut(id) {
            member.media_state.e2ee = active;
        }
    }

    /// Returns a snapshot of all participants' status for the `room_status` message.
    pub fn participants_snapshot(&self) -> Vec<ParticipantStatus> {
        self.members
            .values()
            .map(|m| ParticipantStatus {
                id: m.id,
                display_name: m.display_name.clone(),
                audio_muted: m.media_state.audio_muted,
                video_muted: m.media_state.video_muted,
                screen_sharing: m.media_state.screen_sharing,
                e2ee: m.media_state.e2ee,
                role: m.role,
            })
            .collect()
    }

    /// Returns display names of all members except `exclude`, keyed by participant ID string.
    pub fn display_names(&self, exclude: &ParticipantId) -> HashMap<String, String> {
        self.members
            .values()
            .filter(|m| m.id != *exclude)
            .filter_map(|m| {
                m.display_name
                    .as_ref()
                    .map(|name| (m.id.to_string(), name.clone()))
            })
            .collect()
    }
}

#[cfg(not(feature = "system-apps"))]
impl Room {
    pub(crate) fn apps_snapshot(&self) -> Vec<AppStatus> {
        Vec::new()
    }

    pub(crate) fn has_app(&self, _id: &ParticipantId) -> bool {
        false
    }

    pub(crate) fn notify_apps(&self, _signal: &AppSignal) {}

    pub(crate) fn route_to_app(&self, _to: &ParticipantId, _signal: AppSignal) -> bool {
        false
    }

    pub(crate) fn remember_announcement(&mut self, _id: &ParticipantId, _a: KeyAnnouncement) {}
}

impl Default for Room {
    fn default() -> Self {
        Self::new()
    }
}

// ── Signaling state ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eviction {
    Kicked,
    RoomClosed,
}

struct ConnectionClaim {
    gen: u64,
    sink: WsSink,
    evict: Option<oneshot::Sender<Eviction>>,
}

/// Shared signaling state: rooms indexed by name, with a reverse index
/// from participant to their joined rooms for efficient disconnect cleanup.
pub struct SignalingState {
    /// Room name → room instance.
    rooms: HashMap<String, Room>,
    /// Participant → (sink, list of room names they belong to).
    pub(super) connections: HashMap<ParticipantId, (WsSink, Vec<String>)>,
    /// Per-participant connection generation set by `run_connection`.
    /// Each WebSocket connection gets a unique generation from a static
    /// atomic counter; a stale disconnect can detect that a newer
    /// connection replaced it and skip cleanup.
    connection_gens: HashMap<ParticipantId, ConnectionClaim>,
    /// Server-wide flag exposed in every `RoomStatus` so clients know
    /// the SFU is going to kick non-E2EE peers. Set once at boot via
    /// `set_e2ee_required`.
    e2ee_required: bool,
    max_rooms: Option<usize>,
    /// Where host recording requests go. `None` when the server does not record.
    pub(super) recording_requests: Option<mpsc::Sender<RecordingRequest>>,
    room_status_queue: Option<RoomStatusQueue>,
}

pub(crate) struct RoomStatusQueue {
    pending: std::sync::Mutex<std::collections::HashSet<String>>,
    tx: mpsc::UnboundedSender<String>,
}

pub(crate) const ROOM_STATUS_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

impl SignalingState {
    /// Creates empty state.
    pub fn new() -> Self {
        Self {
            rooms: HashMap::new(),
            connections: HashMap::new(),
            connection_gens: HashMap::new(),
            e2ee_required: false,
            max_rooms: None,
            recording_requests: None,
            room_status_queue: None,
        }
    }

    /// Toggle the global E2EE-required flag. Callers should set this once
    /// at boot before accepting connections.
    /// Caps the number of rooms: a join that would create one more is
    /// refused. `None` leaves the count bounded by the open connections.
    pub fn set_max_rooms(&mut self, max: Option<usize>) {
        self.max_rooms = max;
    }

    fn room_limit_reached(&self, room_id: &str) -> bool {
        self.max_rooms
            .is_some_and(|max| !self.rooms.contains_key(room_id) && self.rooms.len() >= max)
    }

    pub fn set_e2ee_required(&mut self, required: bool) {
        self.e2ee_required = required;
    }

    pub(crate) fn occupancy(&self) -> (usize, usize) {
        let participants = self.rooms.values().map(|r| r.members.len()).sum();
        (self.rooms.len(), participants)
    }

    /// Whether E2EE is mandatory for this server.
    pub fn e2ee_required(&self) -> bool {
        self.e2ee_required
    }

    /// Registers a participant in a room with an optional display name and its admitted role.
    /// Returns `true` if this is the first participant (initiator).
    pub fn join(
        &mut self,
        id: ParticipantId,
        room_id: &str,
        sink: WsSink,
        display_name: Option<String>,
        role: Role,
    ) -> bool {
        let room = self.rooms.entry(room_id.to_owned()).or_default();
        let is_first = room.join(Member::new(id, sink.clone(), display_name, role));

        let conn = self
            .connections
            .entry(id)
            .or_insert_with(|| (sink.clone(), Vec::new()));
        // Always update the sink to the latest connection so that a stale
        // disconnect cannot remove the new member from rooms.
        conn.0 = sink;
        if !conn.1.contains(&room_id.to_owned()) {
            conn.1.push(room_id.to_owned());
        }

        is_first
    }

    /// Removes a participant from a specific room.
    /// Returns `true` if the room is now empty (and was removed).
    pub fn leave(&mut self, id: &ParticipantId, room_id: &str) -> bool {
        let room_empty = if let Some(room) = self.rooms.get_mut(room_id) {
            let empty = room.leave(id);
            room.notify_apps(&AppSignal::ParticipantLeft { id: *id });
            if empty {
                self.rooms.remove(room_id);
            }
            empty
        } else {
            true
        };

        if let Some((_, rooms)) = self.connections.get_mut(id) {
            rooms.retain(|r| r != room_id);
            if rooms.is_empty() {
                self.connections.remove(id);
            }
        }

        room_empty
    }

    /// Removes a participant from ALL rooms (called on disconnect).
    /// Returns the list of affected room names with whether each is now empty.
    pub fn disconnect(&mut self, id: &ParticipantId) -> Vec<(String, bool)> {
        let room_ids: Vec<String> = self
            .connections
            .get(id)
            .map(|(_, rooms)| rooms.clone())
            .unwrap_or_default();

        let mut affected = Vec::with_capacity(room_ids.len());
        for rid in room_ids {
            let empty = self.leave(id, &rid);
            affected.push((rid, empty));
        }

        self.connections.remove(id);
        self.connection_gens.remove(id);
        affected
    }

    /// Returns the current connection generation for a participant.
    pub fn connection_gen(&self, id: &ParticipantId) -> Option<u64> {
        self.connection_gens.get(id).map(|claim| claim.gen)
    }

    fn claim_connection(
        &mut self,
        id: ParticipantId,
        gen: u64,
        sink: &WsSink,
        anonymous: bool,
        superseded: oneshot::Sender<Eviction>,
    ) -> bool {
        let held_by_member = self
            .connections
            .get(&id)
            .is_some_and(|(member_sink, _)| !member_sink.is_closed());
        let held_by_claim = self
            .connection_gens
            .get(&id)
            .is_some_and(|claim| claim.gen != gen && !claim.sink.is_closed());
        if anonymous && (held_by_member || held_by_claim) {
            return false;
        }
        self.connection_gens.insert(
            id,
            ConnectionClaim {
                gen,
                sink: sink.clone(),
                evict: Some(superseded),
            },
        );
        true
    }

    fn claimed_by_another_connection(&self, id: &ParticipantId, sink: &WsSink) -> bool {
        self.connection_gens
            .get(id)
            .is_some_and(|claim| !claim.sink.same_channel(sink))
    }

    pub(crate) fn evict(&mut self, id: &ParticipantId, room_id: &str, reason: Eviction) -> bool {
        let Some(member) = self
            .rooms
            .get(room_id)
            .and_then(|room| room.members.get(id))
        else {
            return false;
        };
        let Some(claim) = self.connection_gens.get_mut(id) else {
            return false;
        };
        if claim.sink.is_closed() || !claim.sink.same_channel(&member.sink) {
            return false;
        }
        claim
            .evict
            .take()
            .is_some_and(|evict| evict.send(reason).is_ok())
    }

    pub(crate) fn close_room(&mut self, room_id: &str) -> usize {
        let ids: Vec<ParticipantId> = self
            .rooms
            .get(room_id)
            .map(|room| room.members.keys().copied().collect())
            .unwrap_or_default();
        ids.iter()
            .filter(|id| self.evict(id, room_id, Eviction::RoomClosed))
            .count()
    }

    pub(crate) fn rooms(&self) -> impl Iterator<Item = (&str, &Room)> {
        self.rooms.iter().map(|(id, room)| (id.as_str(), room))
    }

    /// Returns the room with the given name, if it exists.
    pub fn room(&self, room_id: &str) -> Option<&Room> {
        self.rooms.get(room_id)
    }

    /// Returns a mutable reference to the room, if it exists.
    pub fn room_mut(&mut self, room_id: &str) -> Option<&mut Room> {
        self.rooms.get_mut(room_id)
    }

    /// Returns the sink of a specific participant (for unicast routing).
    pub fn sink(&self, id: &ParticipantId) -> Option<WsSink> {
        self.connections.get(id).map(|(tx, _)| tx.clone())
    }

    /// Returns the sinks of all other participants in a room.
    pub fn peers(&self, room_id: &str, exclude: &ParticipantId) -> Vec<WsSink> {
        self.rooms
            .get(room_id)
            .map(|r| r.peer_sinks(exclude))
            .unwrap_or_default()
    }
}

impl Default for SignalingState {
    fn default() -> Self {
        Self::new()
    }
}

/// Token-bucket limit on the messages a participant may send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RateLimit {
    /// Bucket capacity: messages accepted in a burst.
    pub burst: u32,
    /// Tokens refilled per second.
    pub per_second: u32,
}

impl RateLimit {
    /// A limit with the given burst capacity and per-second refill.
    pub const fn new(burst: u32, per_second: u32) -> Self {
        Self { burst, per_second }
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::new(100, 20)
    }
}

struct TokenBucket {
    limit: RateLimit,
    tokens: f64,
    refilled_at: Instant,
}

impl TokenBucket {
    fn new(limit: RateLimit, now: Instant) -> Self {
        Self {
            limit,
            tokens: f64::from(limit.burst),
            refilled_at: now,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.refilled_at)
            .as_secs_f64();
        self.refilled_at = now;
        self.tokens = (self.tokens + elapsed * f64::from(self.limit.per_second))
            .min(f64::from(self.limit.burst));
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub(crate) const CLIENT_TEXT_LOG_CAP: usize = 256;

pub(crate) fn clip(text: &str) -> &str {
    if text.len() <= CLIENT_TEXT_LOG_CAP {
        return text;
    }
    let mut end = CLIENT_TEXT_LOG_CAP;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

const RATE_LIMIT_REPLY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

fn reply_rate_limited(tx: &WsSink, last_reply: &mut Option<Instant>, now: Instant) {
    if last_reply.is_some_and(|at| now.duration_since(at) < RATE_LIMIT_REPLY_INTERVAL) {
        return;
    }
    *last_reply = Some(now);
    send_error(tx, 429, "rate limited");
}

// ── Hooks ───────────────────────────────────────────────────────────────

/// Extension hooks for the signaling engine.
///
/// Implementors can intercept messages before the default dispatch logic
/// runs, and react to participant disconnections. This is the primary
/// extension point for SFU-style servers that need to handle Offer/Answer
/// themselves while letting the engine manage room membership.
///
/// The trait also exposes injectable security hooks with sensible defaults:
/// - [`on_authenticate`](SignalingHooks::on_authenticate): validates join
///   tokens (default: allows all)
/// - [`on_rate_check`](SignalingHooks::on_rate_check): per-message rate
///   limiting (default: allows all)
/// - [`max_room_members`](SignalingHooks::max_room_members): room capacity
///   (default: 25)
/// - [`max_chat_history`](SignalingHooks::max_chat_history): chat history
///   retention (default: 200)
/// - [`max_room_id_len`](SignalingHooks::max_room_id_len): room ID length
///   limit (default: 64)
/// - [`max_display_name_len`](SignalingHooks::max_display_name_len): display
///   name length limit (default: 64)
pub trait SignalingHooks: Send + Sync + 'static {
    /// Called before the default dispatch for each incoming message.
    ///
    /// Return `true` to suppress the default dispatch (the hook handled it).
    /// Return `false` to let the engine dispatch normally.
    fn on_message(
        &self,
        sdp: &SdpMessage,
        raw: &str,
        pid: ParticipantId,
        self_tx: &WsSink,
        state: &Arc<RwLock<SignalingState>>,
    ) -> impl Future<Output = bool> + Send;

    /// Called once the join of `pid` into `room_id` is admitted and the
    /// member is in the room. `room_created` is true when this join created
    /// the room.
    fn on_joined(&self, _pid: ParticipantId, _room_id: &str, _room_created: bool) {}

    /// Called when a participant disconnects from all rooms.
    fn on_disconnect(
        &self,
        pid: ParticipantId,
        affected_rooms: &[(String, bool)],
        state: &Arc<RwLock<SignalingState>>,
    ) -> impl Future<Output = ()> + Send;

    /// Called when a connection sends its `Join`. Returns what the `token`
    /// proves: an [`Admission`] (identity, display name, role) for a join the
    /// policy accepts, or `Err(reason)` to reject it.
    ///
    /// `claimed` is the participant id chosen by the client, for logging only:
    /// when the hook returns an identity, the engine refuses a join whose
    /// claimed id differs from it, so the client cannot pick its identity.
    ///
    /// Default: anonymous joins are allowed.
    fn on_authenticate(
        &self,
        _claimed: ParticipantId,
        _room_id: &str,
        _token: Option<&str>,
        _context: &ConnectionContext,
    ) -> impl Future<Output = Result<Admission, String>> + Send {
        async { Ok(Admission::anonymous()) }
    }

    /// Called before processing each incoming message. Return `true` to allow
    /// the message through, or `false` to silently drop it.
    ///
    /// Consumers should implement this method with a token bucket, sliding
    /// window, or similar rate-limiting strategy.
    ///
    /// Default: allows all messages.
    fn on_rate_check(&self, _pid: ParticipantId) -> impl Future<Output = bool> + Send {
        async { true }
    }

    fn rate_limit(&self) -> Option<RateLimit> {
        Some(RateLimit::default())
    }

    /// Maximum number of members allowed per room.
    /// Default: 25.
    fn max_room_members(&self) -> usize {
        25
    }

    /// Maximum number of chat messages stored per room for late joiners.
    /// Default: 200.
    fn max_chat_history(&self) -> usize {
        200
    }

    /// Maximum allowed length for room IDs.
    /// Default: 64 characters.
    fn max_room_id_len(&self) -> usize {
        64
    }

    /// Maximum allowed length for display names.
    /// Default: 64 characters.
    fn max_display_name_len(&self) -> usize {
        64
    }

    /// Whether every peer must announce an E2EE key: a peer that does not
    /// send a well-formed `e2ee_public_key` for its own room within
    /// [`e2ee_join_timeout`](SignalingHooks::e2ee_join_timeout) after `Join` is disconnected with an
    /// `e2ee_required` error.
    ///
    /// This only checks that a key was announced. The server cannot see
    /// whether media is encrypted: the SFU forwards RTP either way.
    /// Default: false.
    fn require_e2ee(&self) -> bool {
        false
    }

    /// Window during which a freshly joined peer must announce its E2EE
    /// public key. Only consulted when [`require_e2ee`](SignalingHooks::require_e2ee) is true.
    /// Default: 5 seconds.
    fn e2ee_join_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(5)
    }
}

/// No-op hooks for a plain signaling relay server.
#[cfg(test)]
#[derive(Clone)]
pub struct NoopHooks;

#[cfg(test)]
impl SignalingHooks for NoopHooks {
    async fn on_message(
        &self,
        _sdp: &SdpMessage,
        _raw: &str,
        _pid: ParticipantId,
        _self_tx: &WsSink,
        _state: &Arc<RwLock<SignalingState>>,
    ) -> bool {
        false
    }

    async fn on_disconnect(
        &self,
        _pid: ParticipantId,
        _affected_rooms: &[(String, bool)],
        _state: &Arc<RwLock<SignalingState>>,
    ) {
    }
}

#[cfg(all(test, feature = "tungstenite"))]
/// `NoopHooks` variant that enforces an E2EE handshake deadline.
/// Used by [`RoomServer::require_e2ee`](crate::signaling::room_server::RoomServer::require_e2ee).
pub struct E2eeNoopHooks {
    pub timeout: std::time::Duration,
}

#[cfg(all(test, feature = "tungstenite"))]
impl SignalingHooks for E2eeNoopHooks {
    async fn on_message(
        &self,
        _sdp: &SdpMessage,
        _raw: &str,
        _pid: ParticipantId,
        _self_tx: &WsSink,
        _state: &Arc<RwLock<SignalingState>>,
    ) -> bool {
        false
    }

    async fn on_disconnect(
        &self,
        _pid: ParticipantId,
        _affected_rooms: &[(String, bool)],
        _state: &Arc<RwLock<SignalingState>>,
    ) {
    }

    fn require_e2ee(&self) -> bool {
        true
    }

    fn e2ee_join_timeout(&self) -> std::time::Duration {
        self.timeout
    }
}

// ── Room status broadcast ────────────────────────────────────────────────

/// Broadcasts a `room_status` snapshot to ALL members of the room (including the sender).
/// Requires a write lock already held on `SignalingState`.
pub fn broadcast_room_status(state: &SignalingState, room_id: &str) {
    let Some(queue) = &state.room_status_queue else {
        send_room_status_now(state, room_id);
        return;
    };
    let newly_pending = queue
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(room_id.to_owned());
    if newly_pending && queue.tx.send(room_id.to_owned()).is_err() {
        queue
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(room_id);
        send_room_status_now(state, room_id);
    }
}

fn send_room_status_now(state: &SignalingState, room_id: &str) {
    if let Some(room) = state.room(room_id) {
        let msg = SdpMessage::RoomStatus {
            room_id: room_id.to_owned(),
            participants: room.participants_snapshot(),
            e2ee_required: state.e2ee_required(),
            apps: room.apps_snapshot(),
            recording: room.recording_snapshot(Instant::now()),
        };
        if let Ok(json) = serde_json::to_string(&msg) {
            room.broadcast_all(&json);
        }
    }
}

/// Installs a coalescer: status changes within `window` of the first one
/// produce a single snapshot. The task holds only a weak reference to the
/// state, so it ends when the state is dropped and the channel closes.
/// Must be called while nothing else holds the state lock.
pub(crate) fn spawn_room_status_coalescer(
    state: &Arc<RwLock<SignalingState>>,
    window: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    state
        .try_write()
        .expect("state is not locked while the coalescer is installed")
        .room_status_queue = Some(RoomStatusQueue {
        pending: std::sync::Mutex::new(std::collections::HashSet::new()),
        tx,
    });
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        while let Some(room_id) = rx.recv().await {
            let weak = weak.clone();
            tokio::spawn(async move {
                tokio::time::sleep(window).await;
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let st = state.read().await;
                if let Some(queue) = &st.room_status_queue {
                    queue
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&room_id);
                }
                send_room_status_now(&st, &room_id);
            });
        }
    })
}

/// Drops control characters and keeps at most `max_chars` characters.
fn sanitize_display_name(name: &str, max_chars: usize) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// Whether `key` is the standard base64 encoding of an uncompressed P-256
/// point: 65 bytes starting with `0x04`, so 88 characters starting with `B`
/// and ending with exactly one `=`.
fn is_p256_public_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    bytes.len() == 88
        && bytes[0] == b'B'
        && bytes[87] == b'='
        && bytes[86] != b'='
        && bytes[..87]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}

/// Most sources one `video_subscription` may pause.
const MAX_PAUSED_SOURCES: usize = 256;

/// Longest `identity_key`, `signature` or `encrypted_key` accepted, in
/// bytes. The values clients send are base64 strings of 80 to 96 characters.
const MAX_E2EE_FIELD_BYTES: usize = 256;

/// Names the E2EE message whose key material is longer than any client
/// produces, if `sdp` is one.
fn oversized_e2ee_field(sdp: &SdpMessage) -> Option<&'static str> {
    let too_long = |field: &str| field.len() > MAX_E2EE_FIELD_BYTES;
    match sdp {
        SdpMessage::E2eePublicKey {
            identity_key,
            signature,
            ..
        } if identity_key.as_deref().is_some_and(too_long)
            || signature.as_deref().is_some_and(too_long) =>
        {
            Some("e2ee_public_key")
        }
        SdpMessage::E2eeSenderKey { encrypted_key, .. } if too_long(encrypted_key) => {
            Some("e2ee_sender_key")
        }
        _ => None,
    }
}

/// Serializes a client message from its typed fields, so that a relay never
/// carries JSON the server did not parse.
fn relayed(sdp: &SdpMessage) -> Option<String> {
    serde_json::to_string(sdp).ok()
}

fn send_error(tx: &WsSink, code: u16, message: impl Into<String>) {
    let err = SdpMessage::Error {
        code,
        message: message.into(),
    };
    if let Ok(json) = serde_json::to_string(&err) {
        let _ = tx.send(json);
    }
}

fn request_recording(
    state: &SignalingState,
    self_tx: &WsSink,
    sender_role: Role,
    request: impl FnOnce() -> RecordingRequest,
) {
    if sender_role != Role::Host {
        send_error(self_tx, 403, "recording: host role required");
        return;
    }
    match state
        .recording_requests
        .as_ref()
        .map(|tx| tx.try_send(request()))
    {
        Some(Ok(())) => {}
        Some(Err(TrySendError::Full(_))) => send_error(self_tx, 503, "recording: busy, try again"),
        None | Some(Err(TrySendError::Closed(_))) => {
            send_error(self_tx, 501, "recording: not available on this server")
        }
    }
}

/// Checks that a message after `join` speaks for this connection only:
/// the claimed sender is the connection's participant, the room is the
/// joined room, and any addressee is a member of that room.
async fn check_bound_to_connection(
    sdp: &SdpMessage,
    pid: ParticipantId,
    joined_room: &str,
    gen: u64,
    state: &Arc<RwLock<SignalingState>>,
) -> Result<(), &'static str> {
    if sdp.sender() != Some(pid) {
        return Err("sender is not the connection's participant");
    }
    if sdp.room_id() != Some(joined_room) {
        return Err("room is not the connection's room");
    }
    let st = state.read().await;
    if st.connection_gen(&pid) != Some(gen) {
        return Err("connection superseded");
    }
    if let Some(target) = sdp.target() {
        let in_room = st.room(joined_room).is_some_and(|room| {
            room.get(&target).is_some()
                || (matches!(sdp, SdpMessage::E2eeSenderKey { .. }) && room.has_app(&target))
        });
        if !in_room {
            return Err("addressee is not in the connection's room");
        }
    }
    Ok(())
}

// ── Dispatch ────────────────────────────────────────────────────────────

/// An admitted join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Joined {
    /// Whether the room did not exist before this join.
    pub room_created: bool,
}

/// Dispatches a single signaling message through the engine's default logic.
///
/// The `max_chat_history` parameter controls how many chat messages are
/// retained per room for late joiners (0 keeps none).
/// The `max_room_members` parameter is re-checked atomically under the write
/// lock in the `Join` branch to close the TOCTOU race with the pre-check in
/// `run_connection`.
///
/// Returns `Some` when the message was a join and it was admitted.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch(
    sdp: &SdpMessage,
    raw: &str,
    pid: ParticipantId,
    sender_role: Role,
    self_tx: &WsSink,
    state: &Arc<RwLock<SignalingState>>,
    max_chat_history: usize,
    max_room_members: usize,
) -> Option<Joined> {
    match sdp {
        SdpMessage::Join {
            participant,
            room_id,
            display_name,
            ..
        } => {
            let mut st = state.write().await;

            // A newer connection may have claimed this identity while the
            // caller was waiting; only the current claim writes membership.
            if st.claimed_by_another_connection(participant, self_tx) {
                warn!(participant = %participant, room = %room_id, "join from a superseded connection refused");
                send_error(self_tx, 409, SUPERSEDED);
                return None;
            }

            // Prune zombie members whose WS connection closed but whose
            // disconnect handler hasn't run yet (race on tab refresh).
            if let Some(room) = st.room_mut(room_id) {
                let pruned = room.prune_stale();
                for stale_pid in &pruned {
                    info!(participant = %stale_pid, room = room_id, "pruned stale member on join");
                }
            }

            // Atomic re-check of room capacity under the held write lock.
            // Closes the TOCTOU window between the pre-check in run_connection
            // (read lock, already released) and this insert.
            let full = st
                .room(room_id)
                .is_some_and(|r| r.is_full_for(participant, max_room_members));
            if st.room(room_id).is_some_and(|r| r.has_app(participant)) {
                warn!(participant = %participant, room = %room_id, "join with an app id refused");
                send_error(self_tx, 409, ID_TAKEN);
                return None;
            }
            if st.room_limit_reached(room_id) {
                warn!(participant = %participant, room = %room_id, "room limit reached");
                send_error(self_tx, 503, TOO_MANY_ROOMS);
                return None;
            }
            if full {
                warn!(participant = %participant, room = %room_id, "room full (atomic re-check)");
                let err = SdpMessage::Error {
                    code: 403,
                    message: "room is full".into(),
                };
                if let Ok(json) = serde_json::to_string(&err) {
                    let _ = self_tx.send(json);
                }
                return None;
            }

            let room_created = st.room(room_id).is_none();

            // Collect existing peer IDs and display names *before* joining.
            let existing_peers: Vec<ParticipantId> = st
                .room(room_id)
                .map(|r| r.peer_ids(participant))
                .unwrap_or_default();
            let existing_display_names: HashMap<String, String> = st
                .room(room_id)
                .map(|r| r.display_names(participant))
                .unwrap_or_default();

            let initiator = st.join(
                *participant,
                room_id,
                self_tx.clone(),
                display_name.clone(),
                sender_role,
            );

            // Send Ready with the list of existing peers and their display names.
            let ready = SdpMessage::Ready {
                room_id: room_id.clone(),
                initiator,
                peers: existing_peers,
                display_names: existing_display_names,
                protocol: PROTOCOL_VERSION,
            };
            if let Ok(json) = serde_json::to_string(&ready) {
                let _ = self_tx.send(json);
            }

            // Broadcast room_status snapshot to ALL members (including the new joiner).
            // This replaces the individual PeerJoined WS broadcast.
            broadcast_room_status(&st, room_id);

            // Send chat history to the new joiner
            if let Some(room) = st.room(room_id) {
                for msg_json in room.chat_history() {
                    let _ = self_tx.send(msg_json.clone());
                }
            }

            drop(st);

            info!(participant = %participant, room = room_id, "joined");
            return Some(Joined { room_created });
        }
        SdpMessage::Leave {
            participant,
            room_id,
        } => {
            let mut st = state.write().await;
            st.leave(participant, room_id);

            // Broadcast room_status snapshot to remaining members.
            // This replaces the individual PeerLeft WS broadcast.
            broadcast_room_status(&st, room_id);
            drop(st);

            info!(participant = %participant, room = room_id, "left");
        }
        SdpMessage::Offer { room_id, to, .. } => {
            let st = state.read().await;
            if let Some(target) = to {
                if let Some(peer_tx) = st.sink(target) {
                    let _ = peer_tx.send(raw.to_owned());
                }
            } else {
                let peers = st.peers(room_id, &pid);
                drop(st);
                for peer_tx in peers {
                    let _ = peer_tx.send(raw.to_owned());
                }
            }
        }
        SdpMessage::Answer { to, .. } | SdpMessage::IceCandidate { to, .. } => {
            let st = state.read().await;
            if let Some(peer_tx) = st.sink(to) {
                let _ = peer_tx.send(raw.to_owned());
            }
        }
        // RequestRenegotiation is server→client only; ignore if received from client.
        SdpMessage::RequestRenegotiation { .. } => {}
        SdpMessage::MuteAudio { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_audio_muted(&pid, true);
            }
            broadcast_room_status(&st, room_id);
        }
        SdpMessage::UnmuteAudio { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_audio_muted(&pid, false);
            }
            broadcast_room_status(&st, room_id);
        }
        SdpMessage::MuteVideo { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_video_muted(&pid, true);
            }
            broadcast_room_status(&st, room_id);
        }
        SdpMessage::UnmuteVideo { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_video_muted(&pid, false);
            }
            broadcast_room_status(&st, room_id);
        }
        SdpMessage::ScreenShareStarted { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_screen_sharing(&pid, true);
            }
            let peers = st.peers(room_id, &pid);
            drop(st);
            let json = relayed(sdp)?;
            for peer_tx in peers {
                let _ = peer_tx.send(json.clone());
            }
        }
        SdpMessage::ScreenShareStopped { room_id, .. } => {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_screen_sharing(&pid, false);
            }
            let peers = st.peers(room_id, &pid);
            drop(st);
            let json = relayed(sdp)?;
            for peer_tx in peers {
                let _ = peer_tx.send(json.clone());
            }
        }
        SdpMessage::VideoConfigChanged { room_id, .. } => {
            let st = state.read().await;
            let peers = st.peers(room_id, &pid);
            drop(st);
            let json = relayed(sdp)?;
            for peer_tx in peers {
                let _ = peer_tx.send(json.clone());
            }
        }
        SdpMessage::ChatMessage {
            room_id,
            content,
            timestamp,
            encrypted,
            key_id,
            ..
        } => {
            let mut st = state.write().await;
            let room = st.room_mut(room_id)?;
            let sender = room.get(&pid)?;
            let rebuilt = SdpMessage::ChatMessage {
                from: pid,
                room_id: room_id.clone(),
                display_name: sender.display_name.clone(),
                content: content.clone(),
                timestamp: *timestamp,
                encrypted: *encrypted,
                key_id: *key_id,
            };
            let json = serde_json::to_string(&rebuilt).ok()?;
            room.broadcast_all(&json);
            room.push_chat(&json, max_chat_history);
        }
        // ActiveSpeaker: server-only, ignore if received from client.
        SdpMessage::ActiveSpeaker { .. } => {}
        // E2EE: broadcast public key and key rotation to the room (except sender)
        SdpMessage::E2eePublicKey {
            room_id,
            public_key,
            identity_key,
            signature,
            ..
        } => {
            let json = relayed(sdp)?;
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_e2ee(&pid, true);
                room.broadcast(&json, &pid);
                let announcement = KeyAnnouncement {
                    public_key: public_key.clone(),
                    identity_key: identity_key.clone(),
                    signature: signature.clone(),
                };
                room.remember_announcement(&pid, announcement.clone());
                room.notify_apps(&AppSignal::PublicKey {
                    from: pid,
                    announcement,
                });
            }
            broadcast_room_status(&st, room_id);
        }
        SdpMessage::E2eeKeyRotation {
            room_id, key_id, ..
        } => {
            let json = relayed(sdp)?;
            let mut st = state.write().await;
            if let Some(room) = st.room_mut(room_id) {
                room.set_e2ee(&pid, true);
                room.broadcast(&json, &pid);
                room.notify_apps(&AppSignal::KeyRotation {
                    from: pid,
                    key_id: *key_id,
                });
            }
            broadcast_room_status(&st, room_id);
        }
        // E2EE: unicast encrypted sender key to target participant
        SdpMessage::E2eeSenderKey {
            to,
            room_id,
            key_id,
            encrypted_key,
            ..
        } => {
            let st = state.read().await;
            if let Some(room) = st.room(room_id).filter(|room| room.has_app(to)) {
                room.route_to_app(
                    to,
                    AppSignal::SenderKey {
                        from: pid,
                        key_id: *key_id,
                        encrypted_key: encrypted_key.clone(),
                    },
                );
                return None;
            }
            if let Some(peer_tx) = st.sink(to) {
                let _ = peer_tx.send(relayed(sdp)?);
            }
        }
        SdpMessage::StartRecording { room_id, .. } => {
            let st = state.read().await;
            request_recording(&st, self_tx, sender_role, || RecordingRequest {
                room_id: room_id.clone(),
                by: pid,
                action: RecordingAction::Start,
            });
        }
        SdpMessage::StopRecording { room_id, .. } => {
            let st = state.read().await;
            request_recording(&st, self_tx, sender_role, || RecordingRequest {
                room_id: room_id.clone(),
                by: pid,
                action: RecordingAction::Stop,
            });
        }
        _ => {}
    }
    None
}

// ── Connection lifecycle ────────────────────────────────────────────────

pub(crate) const SERVER_SHUTDOWN: &str = "server shutting down";
const SUPERSEDED: &str = "superseded by a newer connection";
const ID_TAKEN: &str = "participant id is taken";

/// Why the server ends a connection that the client did not close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closing {
    /// The join was refused and the reason is already queued.
    JoinRefused,
    Unauthorized,
    IdTaken,
    Shutdown,
    Kicked,
    RoomClosed,
    Superseded,
    E2eeRequired,
}

impl Closing {
    fn evicted(evicted: Result<Eviction, oneshot::error::RecvError>) -> Self {
        match evicted {
            Ok(Eviction::Kicked) => Self::Kicked,
            Ok(Eviction::RoomClosed) => Self::RoomClosed,
            Err(_) => Self::Superseded,
        }
    }

    fn error(self) -> Option<(u16, &'static str)> {
        Some(match self {
            Self::JoinRefused => return None,
            Self::Unauthorized => (401, "unauthorized"),
            Self::IdTaken => (409, ID_TAKEN),
            Self::Shutdown => (503, SERVER_SHUTDOWN),
            Self::Kicked => (403, "kicked"),
            Self::RoomClosed => (410, "room closed"),
            Self::Superseded => (409, SUPERSEDED),
            Self::E2eeRequired => (403, "e2ee_required"),
        })
    }
}

/// Tells the client why the connection ends, then closes it: with a close
/// frame when the transport supports it, otherwise by leaving its writer a
/// short delay before the caller aborts it.
async fn close_connection(tx: &WsSink, closing: Closing) {
    let (close, error) = match closing.error() {
        Some((code, message)) => {
            let error = serde_json::to_string(&SdpMessage::Error {
                code,
                message: message.to_owned(),
            })
            .ok();
            (
                Close::new(CLOSE_CODE_BASE + code, message, error.clone()),
                error,
            )
        }
        None => (
            Close::new(CLOSE_POLICY_VIOLATION, "join refused", None),
            None,
        ),
    };
    if tx.close(close) {
        if tokio::time::timeout(CLOSE_TIMEOUT, tx.closed())
            .await
            .is_err()
        {
            warn!("connection did not close in time, dropping it");
        }
        return;
    }
    if let Some(json) = error {
        let _ = tx.send(json);
    }
    tokio::time::sleep(CLOSE_FLUSH_DELAY).await;
}

/// Ends a connection's membership when the connection ends for any reason,
/// including a cancelled or panicking task: the cleanup runs in its own task
/// so that it always completes.
struct ConnectionGuard<H: SignalingHooks> {
    state: Arc<RwLock<SignalingState>>,
    hooks: Arc<H>,
    writer: Option<tokio::task::AbortHandle>,
    participant: Option<ParticipantId>,
    gen: u64,
}

impl<H: SignalingHooks> ConnectionGuard<H> {
    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        // Aborting the writer drops its receiver, so `sink.is_closed()` is
        // true for every clone of the sink and `prune_stale` sees the dead
        // connection.
        if let Some(writer) = self.writer.take() {
            writer.abort();
        }
        let pid = self.participant.take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(disconnect(
            Arc::clone(&self.state),
            Arc::clone(&self.hooks),
            pid,
            self.gen,
        )))
    }
}

impl<H: SignalingHooks> Drop for ConnectionGuard<H> {
    fn drop(&mut self) {
        self.release();
    }
}

async fn disconnect<H: SignalingHooks>(
    state: Arc<RwLock<SignalingState>>,
    hooks: Arc<H>,
    pid: ParticipantId,
    gen: u64,
) {
    info!(participant = %pid, "disconnected");

    // A newer connection that replaced this one owns the membership now.
    let affected = {
        let mut st = state.write().await;
        if st.connection_gen(&pid) != Some(gen) {
            info!(participant = %pid, gen, "skipping stale disconnect (peer reconnected)");
            return;
        }
        st.disconnect(&pid)
    };

    if affected.is_empty() {
        warn!(participant = %pid, "disconnect: no affected rooms");
    }

    for (room_id, _) in &affected {
        let st = state.read().await;
        info!(
            participant = %pid,
            room = %room_id,
            "broadcasting room_status after disconnect"
        );
        broadcast_room_status(&st, room_id);
    }

    hooks.on_disconnect(pid, &affected, &state).await;
}

/// Runs the full lifecycle of a single connection through the signaling engine.
///
/// This is the core loop: read → parse → hooks → dispatch → cleanup.
/// It is transport-agnostic — the caller provides an [`IncomingConnection`]
/// obtained from any transport listener.
pub async fn run_connection<H: SignalingHooks, F: Future<Output = ()>>(
    conn: IncomingConnection,
    state: Arc<RwLock<SignalingState>>,
    hooks: Arc<H>,
    stop: F,
) {
    tokio::pin!(stop);
    let IncomingConnection {
        mut reader,
        writer: tx,
        writer_handle,
        context,
    } = conn;

    let mut participant_id: Option<ParticipantId> = None;
    let mut joined_room = String::new();
    let mut connection_role = Role::Member;

    // Each connection gets a unique generation from a process-wide counter.
    // When the same participant reconnects, the new connection overwrites
    // the generation; the old connection's cleanup detects this and skips.
    static NEXT_CONN_GEN: AtomicU64 = AtomicU64::new(1);
    let my_gen = NEXT_CONN_GEN.fetch_add(1, Ordering::Relaxed);
    let (superseded_tx, mut superseded_rx) = oneshot::channel::<Eviction>();
    let mut superseded_tx = Some(superseded_tx);
    let mut guard = ConnectionGuard {
        state: Arc::clone(&state),
        hooks: Arc::clone(&hooks),
        writer: writer_handle,
        participant: None,
        gen: my_gen,
    };

    // Deadline to receive an `e2ee_public_key` from this connection. Armed
    // after `Join` when `require_e2ee()` is true, disarmed when the key
    // arrives. If it fires, the connection is closed with an error.
    let mut e2ee_deadline: Option<Pin<Box<Sleep>>> = None;

    let join_deadline = tokio::time::sleep(JOIN_TIMEOUT);
    tokio::pin!(join_deadline);
    let mut messages_before_join: u32 = 0;
    let mut bucket = hooks
        .rate_limit()
        .map(|limit| TokenBucket::new(limit, Instant::now()));
    let mut last_limit_reply: Option<Instant> = None;

    let closing = loop {
        let msg = tokio::select! {
            biased;
            _ = &mut stop => break Some(Closing::Shutdown),
            _ = &mut join_deadline, if participant_id.is_none() => {
                warn!("no admitted join before the join timeout — disconnecting");
                break None;
            }
            _ = tx.closed() => break None,
            evicted = &mut superseded_rx, if participant_id.is_some() => {
                break Some(Closing::evicted(evicted));
            }
            _ = async {
                match e2ee_deadline.as_mut() {
                    Some(deadline) => deadline.await,
                    None => std::future::pending().await,
                }
            }, if e2ee_deadline.is_some() => break Some(Closing::E2eeRequired),
            msg = reader.recv() => msg,
        };
        let Some(msg) = msg else { break None };

        if let Some(bucket) = bucket.as_mut() {
            let now = Instant::now();
            if !bucket.take(now) {
                warn!(participant = ?participant_id, "rate limited");
                reply_rate_limited(&tx, &mut last_limit_reply, now);
                continue;
            }
        }

        if participant_id.is_none() {
            messages_before_join += 1;
            if messages_before_join > MAX_MESSAGES_BEFORE_JOIN {
                warn!("too many messages before join — disconnecting");
                break None;
            }
        }

        let sdp: SdpMessage = match serde_json::from_str(&msg) {
            Ok(m) => m,
            Err(e) => {
                warn!(error = ?clip(&e.to_string()), "invalid message");
                continue;
            }
        };

        if participant_id.is_none() {
            if let SdpMessage::Join {
                participant,
                room_id,
                display_name,
                token,
                protocol,
            } = &sdp
            {
                // ── Validate room ID ───────────────────────────────────
                let max_room_id = hooks.max_room_id_len();
                if room_id.len() > max_room_id
                    || room_id.is_empty()
                    || room_id.chars().any(|c| c.is_control())
                {
                    let err = SdpMessage::Error {
                        code: 400,
                        message: format!(
                            "invalid room_id (max {max_room_id} chars, no control chars)"
                        ),
                    };
                    if let Ok(json) = serde_json::to_string(&err) {
                        let _ = tx.send(json);
                    }
                    continue;
                }

                if !protocol.is_none_or(supports_protocol) {
                    warn!(participant = %participant, ?protocol, "unsupported protocol version");
                    send_error(
                        &tx,
                        426,
                        format!(
                            "unsupported protocol version, this server speaks {PROTOCOL_VERSION}"
                        ),
                    );
                    break Some(Closing::JoinRefused);
                }

                // ── Authenticate ───────────────────────────────────────
                let auth = match &context.admission {
                    Some(admission) => Ok(admission.clone()),
                    None => tokio::select! {
                        biased;
                        _ = &mut stop => break Some(Closing::Shutdown),
                        _ = tx.closed() => break None,
                        auth = hooks.on_authenticate(*participant, room_id, token.as_deref(), &context) => auth,
                    },
                };
                let auth = match auth {
                    Ok(admission) => match admission.identity {
                        Some(identity) if identity != *participant => {
                            Err("participant id does not match token".to_owned())
                        }
                        _ => Ok(admission),
                    },
                    Err(reason) => Err(reason),
                };
                let admission = match auth {
                    Ok(admission) => admission,
                    Err(reason) => {
                        warn!(participant = %participant, room = room_id, reason = ?clip(&reason), "auth rejected");
                        break Some(Closing::Unauthorized);
                    }
                };

                // ── Sanitize display name ──────────────────────────────
                let max_name = hooks.max_display_name_len();
                let sanitized_name = admission
                    .display_name
                    .as_deref()
                    .map(|name| sanitize_display_name(name, max_name))
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| {
                        display_name
                            .as_deref()
                            .map(|name| sanitize_display_name(name, max_name))
                    });

                // ── Check room capacity ────────────────────────────────
                {
                    let st = state.read().await;
                    if let Some(room) = st.room(room_id) {
                        if room.is_full_for(participant, hooks.max_room_members()) {
                            warn!(participant = %participant, room = room_id, "room full");
                            let err = SdpMessage::Error {
                                code: 403,
                                message: "room is full".into(),
                            };
                            if let Ok(json) = serde_json::to_string(&err) {
                                let _ = tx.send(json);
                            }
                            continue;
                        }
                    }
                }

                let claimed = match superseded_tx.take() {
                    Some(superseded) => state.write().await.claim_connection(
                        *participant,
                        my_gen,
                        &tx,
                        admission.identity.is_none(),
                        superseded,
                    ),
                    None => false,
                };
                if !claimed {
                    warn!(participant = %participant, room = room_id, "anonymous join with a live id refused");
                    break Some(Closing::IdTaken);
                }
                participant_id = Some(*participant);
                guard.participant = participant_id;
                connection_role = admission.role;

                // Rebuild the Join message with the sanitized display name
                let sanitized_sdp = SdpMessage::Join {
                    participant: *participant,
                    room_id: room_id.clone(),
                    display_name: sanitized_name,
                    token: None,
                    protocol: *protocol,
                };
                let sanitized_raw =
                    serde_json::to_string(&sanitized_sdp).unwrap_or_else(|_| msg.clone());

                let pid = *participant;
                let handled = hooks
                    .on_message(&sanitized_sdp, &sanitized_raw, pid, &tx, &state)
                    .await;
                let joined = if handled {
                    None
                } else {
                    dispatch(
                        &sanitized_sdp,
                        &sanitized_raw,
                        pid,
                        connection_role,
                        &tx,
                        &state,
                        hooks.max_chat_history(),
                        hooks.max_room_members(),
                    )
                    .await
                };
                if let Some(joined) = joined {
                    hooks.on_joined(pid, room_id, joined.room_created);
                }

                if !handled && joined.is_none() {
                    warn!(participant = %pid, room = room_id, "join not admitted, closing connection");
                    break Some(Closing::JoinRefused);
                }

                joined_room = room_id.clone();

                // ── Arm the E2EE handshake deadline ────────────────────
                if hooks.require_e2ee() {
                    e2ee_deadline = Some(Box::pin(tokio::time::sleep(hooks.e2ee_join_timeout())));
                }

                continue;
            } else {
                continue;
            }
        }

        let pid = participant_id.expect("set above");

        // The hook belongs to the host and may wait on a remote store:
        // shutdown and eviction must not wait behind it.
        let allowed = tokio::select! {
            biased;
            _ = &mut stop => break Some(Closing::Shutdown),
            evicted = &mut superseded_rx => break Some(Closing::evicted(evicted)),
            _ = tx.closed() => break None,
            allowed = hooks.on_rate_check(pid) => allowed,
        };
        if !allowed {
            warn!(participant = %pid, kind = sdp.kind(), "rate limited");
            reply_rate_limited(&tx, &mut last_limit_reply, Instant::now());
            continue;
        }

        if matches!(&sdp, SdpMessage::Join { .. }) {
            warn!(participant = %pid, "second join on the same connection rejected");
            send_error(&tx, 409, "already joined: one room per connection");
            continue;
        }

        if let Err(reason) =
            check_bound_to_connection(&sdp, pid, &joined_room, my_gen, &state).await
        {
            warn!(participant = %pid, kind = sdp.kind(), "dropped: {reason}");
            continue;
        }

        if let SdpMessage::ChatMessage { content, .. } = &sdp {
            if json_escaped_len(content) > MAX_CHAT_CONTENT_BYTES {
                warn!(participant = %pid, "dropped: chat message too long");
                send_error(&tx, 413, "chat message too long");
                continue;
            }
        }

        if let SdpMessage::VideoSubscription { paused, .. } = &sdp {
            if paused.len() > MAX_PAUSED_SOURCES {
                warn!(participant = %pid, "dropped: video_subscription too long");
                send_error(&tx, 400, "malformed video_subscription");
                continue;
            }
        }

        if matches!(&sdp, SdpMessage::Leave { .. }) {
            info!(participant = %pid, room = %joined_room, "leave: closing connection");
            break None;
        }

        if let Some(kind) = oversized_e2ee_field(&sdp) {
            warn!(participant = %pid, kind, "oversized e2ee field dropped");
            send_error(&tx, 400, format!("malformed {kind}"));
            continue;
        }

        // Past the connection guard, the key comes from this participant
        // for its own room. A malformed key is refused and does not count.
        if let SdpMessage::E2eePublicKey { public_key, .. } = &sdp {
            if !is_p256_public_key(public_key) {
                warn!(participant = %pid, "malformed e2ee_public_key dropped");
                send_error(&tx, 400, "malformed e2ee_public_key");
                continue;
            }
            e2ee_deadline = None;
        }

        // Let hooks intercept the message first.
        let handled = hooks.on_message(&sdp, &msg, pid, &tx, &state).await;
        if !handled {
            dispatch(
                &sdp,
                &msg,
                pid,
                connection_role,
                &tx,
                &state,
                hooks.max_chat_history(),
                hooks.max_room_members(),
            )
            .await;
        }
    };

    if let Some(closing) = closing {
        warn!(participant = ?participant_id, reason = ?closing, "closing connection");
        close_connection(&tx, closing).await;
    }

    if let Some(cleanup) = guard.release() {
        if let Err(e) = cleanup.await {
            warn!(participant = ?participant_id, error = %e, "disconnect cleanup did not complete");
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::{ParticipantId, Role};
    use crate::signaling::transport::ConnectionReader;
    use tokio::sync::mpsc;

    #[test]
    fn escaped_length_matches_serde_json() {
        let all_ascii: String = (0u8..128).map(char::from).collect();
        for text in [
            String::new(),
            "plain".to_owned(),
            all_ascii,
            "é\u{2028}😀\"\\".to_owned(),
            "\u{1}".repeat(8),
        ] {
            let serialized = serde_json::to_string(&text).unwrap();
            assert_eq!(json_escaped_len(&text), serialized.len() - 2, "{text:?}");
        }
    }

    #[tokio::test]
    async fn a_join_beyond_max_rooms_is_refused_and_existing_rooms_stay_open() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        state.write().await.set_max_rooms(Some(1));
        let join = |pid: ParticipantId, room: &str| {
            let sdp = SdpMessage::Join {
                participant: pid,
                room_id: room.to_owned(),
                display_name: None,
                token: None,
                protocol: None,
            };
            let raw = serde_json::to_string(&sdp).unwrap();
            (sdp, raw)
        };
        let (a, b, c) = (
            ParticipantId::random(),
            ParticipantId::random(),
            ParticipantId::random(),
        );
        let (a_tx, _a_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (b_tx, mut b_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (c_tx, _c_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);

        let (sdp, raw) = join(a, "first");
        assert!(dispatch(&sdp, &raw, a, Role::Member, &a_tx, &state, 10, 10)
            .await
            .is_some());
        let (sdp, raw) = join(b, "second");
        assert!(dispatch(&sdp, &raw, b, Role::Member, &b_tx, &state, 10, 10)
            .await
            .is_none());
        let refused: SdpMessage = serde_json::from_str(&b_rx.recv().await.unwrap()).unwrap();
        assert!(matches!(refused, SdpMessage::Error { code: 503, .. }));
        let (sdp, raw) = join(c, "first");
        assert!(dispatch(&sdp, &raw, c, Role::Member, &c_tx, &state, 10, 10)
            .await
            .is_some());
        assert!(state.read().await.room("second").is_none());
    }

    #[test]
    fn chat_history_keeps_the_newest_entries() {
        let mut room = Room::new();
        for n in 0..5 {
            room.push_chat(&n.to_string(), 3);
        }
        assert_eq!(room.chat_history(), ["2", "3", "4"]);
    }

    #[test]
    fn chat_history_of_zero_keeps_nothing() {
        let mut room = Room::new();
        room.push_chat("a", 0);
        room.push_chat("b", 0);
        assert!(room.chat_history().is_empty());
    }

    /// Fill a room to exactly `cap` members via `dispatch`, then verify that
    /// a (cap+1)-th `Join` via `dispatch` is rejected with a 403 and does NOT
    /// increase room membership. This exercises the atomic re-check added
    /// under the write lock in the `Join` branch.
    ///
    /// Note: we keep all sinks alive for the duration of the test so that
    /// `prune_stale` (which checks `sink.is_closed()`) does not evict the
    /// existing members before the overflow join is attempted.
    #[test]
    fn p256_public_key_shape() {
        let valid = format!("B{}=", "A".repeat(86));
        assert!(is_p256_public_key(&valid));
        assert!(!is_p256_public_key("k"));
        assert!(!is_p256_public_key(&format!("A{}=", "A".repeat(86))));
        assert!(!is_p256_public_key(&format!("B{}==", "A".repeat(85))));
        assert!(!is_p256_public_key(&format!("B{}=", "!".repeat(86))));
    }

    #[test]
    fn display_name_is_cut_on_a_character_boundary() {
        let name = format!("{}é", "a".repeat(63));
        assert_eq!(sanitize_display_name(&name, 64), name);
        let long = "é".repeat(100);
        assert_eq!(sanitize_display_name(&long, 64).chars().count(), 64);
        assert_eq!(sanitize_display_name("a\u{0}b\nc", 64), "abc");
    }

    #[tokio::test]
    async fn test_dispatch_rejects_overfull_join() {
        let cap: usize = 2;
        let state: Arc<RwLock<SignalingState>> = Arc::new(RwLock::new(SignalingState::new()));
        let room_id = "capacity-test-room";

        // Keep all sink halves alive so prune_stale does not evict members.
        let mut _live_sinks: Vec<mpsc::Receiver<String>> = Vec::new();

        // Fill the room to `cap` members.
        for _ in 0..cap {
            let pid = ParticipantId::random();
            let (sink_tx, sink_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
            _live_sinks.push(sink_rx);
            let join_msg = SdpMessage::Join {
                participant: pid,
                room_id: room_id.to_owned(),
                display_name: None,
                token: None,
                protocol: None,
            };
            let raw = serde_json::to_string(&join_msg).unwrap();
            dispatch(
                &join_msg,
                &raw,
                pid,
                Role::Member,
                &sink_tx,
                &state,
                1000,
                cap,
            )
            .await;
        }

        // Verify the room is at capacity.
        {
            let st = state.read().await;
            assert_eq!(
                st.room(room_id).map(|r| r.member_count()).unwrap_or(0),
                cap,
                "room should be at cap before the over-limit join"
            );
        }

        // Attempt to join one more participant.
        let overflow_pid = ParticipantId::random();
        let (overflow_tx, mut overflow_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let overflow_join = SdpMessage::Join {
            participant: overflow_pid,
            room_id: room_id.to_owned(),
            display_name: None,
            token: None,
            protocol: None,
        };
        let overflow_raw = serde_json::to_string(&overflow_join).unwrap();
        dispatch(
            &overflow_join,
            &overflow_raw,
            overflow_pid,
            Role::Member,
            &overflow_tx,
            &state,
            1000,
            cap,
        )
        .await;

        // The room count MUST NOT have increased.
        {
            let st = state.read().await;
            assert_eq!(
                st.room(room_id).map(|r| r.member_count()).unwrap_or(0),
                cap,
                "room member count must not increase beyond cap"
            );
        }

        // The overflow participant must have received a 403 error.
        let mut got_403 = false;
        while let Ok(raw_json) = overflow_rx.try_recv() {
            if let Ok(SdpMessage::Error { code, .. }) =
                serde_json::from_str::<SdpMessage>(&raw_json)
            {
                if code == 403 {
                    got_403 = true;
                    break;
                }
            }
        }
        assert!(got_403, "overflow joiner must receive a 403 error");
    }

    fn drain_statuses(out: &mut mpsc::Receiver<String>) -> Vec<(String, Vec<ParticipantStatus>)> {
        let mut found = Vec::new();
        while let Ok(raw) = out.try_recv() {
            if let Ok(SdpMessage::RoomStatus {
                room_id,
                participants,
                ..
            }) = serde_json::from_str(&raw)
            {
                found.push((room_id, participants));
            }
        }
        found
    }

    fn join_member(st: &mut SignalingState, room: &str) -> (ParticipantId, mpsc::Receiver<String>) {
        let pid = ParticipantId::random();
        let (sink, out) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        st.join(pid, room, sink, None, Role::Member);
        (pid, out)
    }

    const TEST_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_produces_one_room_status_with_the_final_state() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let _task = spawn_room_status_coalescer(&state, TEST_WINDOW);
        let (pid, mut out) = {
            let mut st = state.write().await;
            join_member(&mut st, "r")
        };
        for i in 0..10 {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut("r") {
                room.set_audio_muted(&pid, i % 2 == 0);
            }
            broadcast_room_status(&st, "r");
        }
        {
            let mut st = state.write().await;
            if let Some(room) = st.room_mut("r") {
                room.set_audio_muted(&pid, true);
            }
            broadcast_room_status(&st, "r");
        }
        assert!(drain_statuses(&mut out).is_empty());
        tokio::time::sleep(TEST_WINDOW * 2).await;
        let statuses = drain_statuses(&mut out);
        assert_eq!(statuses.len(), 1);
        assert!(entry(&statuses[0].1, pid).audio_muted);
    }

    #[tokio::test(start_paused = true)]
    async fn rooms_flush_independently() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let _task = spawn_room_status_coalescer(&state, TEST_WINDOW);
        let (mut out_a, mut out_b) = {
            let mut st = state.write().await;
            let (_, out_a) = join_member(&mut st, "a");
            let (_, out_b) = join_member(&mut st, "b");
            for _ in 0..3 {
                broadcast_room_status(&st, "a");
                broadcast_room_status(&st, "b");
            }
            (out_a, out_b)
        };
        tokio::time::sleep(TEST_WINDOW * 2).await;
        let a = drain_statuses(&mut out_a);
        let b = drain_statuses(&mut out_b);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, "a");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].0, "b");
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_after_the_flush_schedules_a_second_broadcast() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let _task = spawn_room_status_coalescer(&state, TEST_WINDOW);
        let (_, mut out) = {
            let mut st = state.write().await;
            let member = join_member(&mut st, "r");
            broadcast_room_status(&st, "r");
            member
        };
        tokio::time::sleep(TEST_WINDOW * 2).await;
        assert_eq!(drain_statuses(&mut out).len(), 1);
        broadcast_room_status(&*state.read().await, "r");
        broadcast_room_status(&*state.read().await, "r");
        tokio::time::sleep(TEST_WINDOW * 2).await;
        assert_eq!(drain_statuses(&mut out).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_coalescer_every_call_is_immediate() {
        let mut st = SignalingState::new();
        let (_, mut out) = join_member(&mut st, "r");
        for _ in 0..3 {
            broadcast_room_status(&st, "r");
        }
        assert_eq!(drain_statuses(&mut out).len(), 3);
    }

    struct ChannelReader(mpsc::UnboundedReceiver<String>);

    impl ConnectionReader for ChannelReader {
        fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(self.0.recv())
        }
    }

    pub(crate) struct FixedAdmission(pub(crate) Admission);

    impl SignalingHooks for FixedAdmission {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        async fn on_authenticate(
            &self,
            _claimed: ParticipantId,
            _room_id: &str,
            _token: Option<&str>,
            _context: &crate::signaling::transport::ConnectionContext,
        ) -> Result<Admission, String> {
            Ok(self.0.clone())
        }
    }

    pub(crate) struct Client {
        pub(crate) input: mpsc::UnboundedSender<String>,
        pub(crate) output: mpsc::Receiver<String>,
    }

    impl Client {
        pub(crate) fn connect<H: SignalingHooks>(
            state: &Arc<RwLock<SignalingState>>,
            hooks: H,
        ) -> Self {
            Self::connect_until(state, hooks, std::future::pending()).0
        }

        pub(crate) fn connect_until<H: SignalingHooks>(
            state: &Arc<RwLock<SignalingState>>,
            hooks: H,
            stop: impl Future<Output = ()> + Send + 'static,
        ) -> (Self, tokio::task::JoinHandle<()>) {
            let (input, rx) = mpsc::unbounded_channel();
            let (writer, output) = WsSink::channel(OUTBOUND_QUEUE_CAP);
            let conn = IncomingConnection {
                reader: Box::new(ChannelReader(rx)),
                writer,
                writer_handle: None,
                context: crate::signaling::transport::ConnectionContext::new(),
            };
            let task = tokio::spawn(run_connection(
                conn,
                Arc::clone(state),
                Arc::new(hooks),
                stop,
            ));
            (Self { input, output }, task)
        }

        pub(crate) fn mute(&self, pid: ParticipantId) {
            let mute = SdpMessage::MuteAudio {
                from: pid,
                room_id: "room".to_owned(),
            };
            self.input
                .send(serde_json::to_string(&mute).unwrap())
                .unwrap();
        }

        pub(crate) fn join(&self, pid: ParticipantId, display_name: Option<&str>) {
            let join = SdpMessage::Join {
                participant: pid,
                room_id: "room".to_owned(),
                display_name: display_name.map(str::to_owned),
                token: None,
                protocol: None,
            };
            self.input
                .send(serde_json::to_string(&join).unwrap())
                .unwrap();
        }

        pub(crate) async fn next(&mut self) -> SdpMessage {
            let raw = tokio::time::timeout(std::time::Duration::from_secs(2), self.output.recv())
                .await
                .expect("timeout")
                .expect("closed");
            serde_json::from_str(&raw).unwrap()
        }

        pub(crate) async fn ready(&mut self) -> HashMap<String, String> {
            loop {
                if let SdpMessage::Ready { display_names, .. } = self.next().await {
                    return display_names;
                }
            }
        }

        pub(crate) async fn room_status(&mut self) -> Vec<ParticipantStatus> {
            loop {
                if let SdpMessage::RoomStatus { participants, .. } = self.next().await {
                    return participants;
                }
            }
        }
    }

    fn entry(participants: &[ParticipantStatus], pid: ParticipantId) -> &ParticipantStatus {
        participants.iter().find(|p| p.id == pid).expect("entry")
    }

    struct CappedIdentified(usize);

    impl SignalingHooks for CappedIdentified {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        async fn on_authenticate(
            &self,
            claimed: ParticipantId,
            _room_id: &str,
            _token: Option<&str>,
            _context: &crate::signaling::transport::ConnectionContext,
        ) -> Result<Admission, String> {
            Ok(Admission::identified(claimed))
        }

        fn max_room_members(&self) -> usize {
            self.0
        }
    }

    #[tokio::test]
    async fn refresh_rejoins_a_full_room_before_the_old_connection_is_cleaned() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let b = ParticipantId::random();
        let mut old_a = Client::connect(&state, CappedIdentified(2));
        old_a.join(a, None);
        old_a.ready().await;
        let mut other = Client::connect(&state, CappedIdentified(2));
        other.join(b, None);
        other.ready().await;

        let mut new_a = Client::connect(&state, CappedIdentified(2));
        new_a.join(a, None);
        loop {
            match new_a.next().await {
                SdpMessage::Ready { .. } => break,
                SdpMessage::Error { code, message } => panic!("{code} {message}"),
                _ => {}
            }
        }
        let st = state.read().await;
        assert_eq!(st.room("room").map(Room::member_count), Some(2));
    }

    #[tokio::test]
    async fn host_admission_is_broadcast_in_room_status() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut client = Client::connect(
            &state,
            FixedAdmission(Admission::identified(a).with_role(Role::Host)),
        );
        client.join(a, None);
        let status = client.room_status().await;
        assert_eq!(entry(&status, a).role, Role::Host);

        let b = ParticipantId::random();
        let mut second = Client::connect(&state, NoopHooks);
        second.join(b, None);
        let status = second.room_status().await;
        assert_eq!(entry(&status, a).role, Role::Host);
        assert_eq!(entry(&status, b).role, Role::Member);
    }

    #[tokio::test]
    async fn default_hook_admits_member() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut client = Client::connect(&state, NoopHooks);
        client.join(a, None);
        let status = client.room_status().await;
        assert_eq!(entry(&status, a).role, Role::Member);
    }

    #[tokio::test]
    async fn admission_name_overrides_client_name() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut first = Client::connect(
            &state,
            FixedAdmission(Admission::identified(a).with_display_name("Awen MILLE")),
        );
        first.join(a, Some("Fake"));
        let status = first.room_status().await;
        assert_eq!(
            entry(&status, a).display_name.as_deref(),
            Some("Awen MILLE")
        );

        let b = ParticipantId::random();
        let mut second = Client::connect(&state, NoopHooks);
        second.join(b, Some("Bob"));
        let names = second.ready().await;
        assert_eq!(
            names.get(&a.to_string()).map(String::as_str),
            Some("Awen MILLE")
        );
    }

    #[tokio::test]
    async fn empty_admission_name_falls_back_to_client_name() {
        for blank in ["", "   ", "\u{0007}\u{0001}"] {
            let state = Arc::new(RwLock::new(SignalingState::new()));
            let a = ParticipantId::random();
            let mut client = Client::connect(
                &state,
                FixedAdmission(Admission::identified(a).with_display_name(blank)),
            );
            client.join(a, Some("Bob"));
            let status = client.room_status().await;
            assert_eq!(entry(&status, a).display_name.as_deref(), Some("Bob"));
        }
    }

    #[tokio::test]
    async fn admission_name_is_sanitized() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let hooks = FixedAdmission(Admission::identified(a).with_display_name("A\u{0007}wen"));
        let expected = sanitize_display_name("A\u{0007}wen", hooks.max_display_name_len());
        let mut client = Client::connect(&state, hooks);
        client.join(a, None);
        let status = client.room_status().await;
        assert_eq!(
            entry(&status, a).display_name.as_deref(),
            Some(expected.as_str())
        );
    }

    #[tokio::test]
    async fn client_role_field_is_ignored() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut client = Client::connect(&state, NoopHooks);
        let raw =
            format!(r#"{{"type":"join","participant":"{a}","room_id":"room","role":"host"}}"#);
        client.input.send(raw).unwrap();
        let status = client.room_status().await;
        assert_eq!(entry(&status, a).role, Role::Member);
    }

    #[tokio::test]
    async fn reconnect_takes_new_admission_role() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut first = Client::connect(&state, FixedAdmission(Admission::identified(a)));
        first.join(a, None);
        assert_eq!(entry(&first.room_status().await, a).role, Role::Member);

        let mut second = Client::connect(
            &state,
            FixedAdmission(Admission::identified(a).with_role(Role::Host)),
        );
        second.join(a, None);
        assert_eq!(entry(&second.room_status().await, a).role, Role::Host);
        let st = state.read().await;
        assert_eq!(
            st.room("room").and_then(|r| r.get(&a)).map(|m| m.role),
            Some(Role::Host)
        );
    }

    async fn error_code(client: &mut Client) -> u16 {
        loop {
            if let SdpMessage::Error { code, .. } = client.next().await {
                return code;
            }
        }
    }

    async fn closed(client: &mut Client) -> bool {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while client.output.recv().await.is_some() {}
        })
        .await
        .is_ok()
    }

    fn join_speaking(client: &Client, pid: ParticipantId, protocol: Option<u32>) {
        let join = SdpMessage::Join {
            participant: pid,
            room_id: "room".to_owned(),
            display_name: None,
            token: None,
            protocol,
        };
        client
            .input
            .send(serde_json::to_string(&join).unwrap())
            .unwrap();
    }

    #[tokio::test]
    async fn a_join_with_another_protocol_version_is_refused_with_426() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let mut client = Client::connect(&state, NoopHooks);
        join_speaking(&client, ParticipantId::random(), Some(PROTOCOL_VERSION + 1));
        assert_eq!(error_code(&mut client).await, 426);
        assert!(closed(&mut client).await);
        assert!(state.read().await.room("room").is_none());
    }

    #[tokio::test]
    async fn ready_names_the_protocol_version_for_current_and_unversioned_clients() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        for protocol in [None, Some(PROTOCOL_VERSION)] {
            let mut client = Client::connect(&state, NoopHooks);
            join_speaking(&client, ParticipantId::random(), protocol);
            let ready = loop {
                if let SdpMessage::Ready { protocol, .. } = client.next().await {
                    break protocol;
                }
            };
            assert_eq!(ready, PROTOCOL_VERSION);
        }
    }

    #[tokio::test]
    async fn anonymous_join_cannot_take_a_live_id() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut first = Client::connect(&state, NoopHooks);
        first.join(a, Some("First"));
        first.room_status().await;

        let mut intruder = Client::connect(&state, NoopHooks);
        intruder.join(a, Some("Intruder"));
        assert_eq!(error_code(&mut intruder).await, 409);
        assert!(closed(&mut intruder).await);

        let b = ParticipantId::random();
        let mut third = Client::connect(&state, NoopHooks);
        third.join(b, None);
        let names = third.ready().await;
        assert_eq!(names.get(&a.to_string()).map(String::as_str), Some("First"));
        let status = first.room_status().await;
        assert!(status.iter().any(|p| p.id == b));
    }

    #[tokio::test]
    async fn identified_rejoin_closes_the_old_connection() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut first = Client::connect(&state, FixedAdmission(Admission::identified(a)));
        first.join(a, None);
        first.room_status().await;

        let mut second = Client::connect(&state, FixedAdmission(Admission::identified(a)));
        second.join(a, None);
        second.room_status().await;

        assert_eq!(error_code(&mut first).await, 409);
        assert!(closed(&mut first).await);
        let st = state.read().await;
        assert!(st.room("room").and_then(|r| r.get(&a)).is_some());
    }

    #[tokio::test]
    async fn superseded_connection_cannot_send() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let (sink, _rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (superseded, _superseded_rx) = oneshot::channel();
        {
            let mut st = state.write().await;
            assert!(st.claim_connection(a, 2, &sink, false, superseded));
            st.join(a, "room", sink, None, Role::Member);
        }
        let msg = SdpMessage::MuteAudio {
            from: a,
            room_id: "room".to_owned(),
        };
        assert!(check_bound_to_connection(&msg, a, "room", 2, &state)
            .await
            .is_ok());
        assert!(check_bound_to_connection(&msg, a, "room", 1, &state)
            .await
            .is_err());
    }

    #[derive(Clone, Default)]
    struct CountingDisconnects {
        disconnects: Arc<std::sync::atomic::AtomicUsize>,
        panic_on_rate_check: bool,
    }

    impl SignalingHooks for CountingDisconnects {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
            self.disconnects.fetch_add(1, Ordering::SeqCst);
        }

        async fn on_rate_check(&self, _pid: ParticipantId) -> bool {
            assert!(!self.panic_on_rate_check, "host hook panicked");
            true
        }
    }

    async fn wait_for_cleanup(state: &Arc<RwLock<SignalingState>>, hooks: &CountingDisconnects) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.read().await.room("room").is_some()
                || hooks.disconnects.load(Ordering::SeqCst) == 0
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("member removed and hooks told");
    }

    #[tokio::test]
    async fn cancelled_connection_task_removes_its_member() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let hooks = CountingDisconnects::default();
        let a = ParticipantId::random();
        let (mut client, task) =
            Client::connect_until(&state, hooks.clone(), std::future::pending());
        client.join(a, None);
        client.room_status().await;

        task.abort();

        wait_for_cleanup(&state, &hooks).await;
        assert_eq!(hooks.disconnects.load(Ordering::SeqCst), 1);
        assert!(state.read().await.connection_gen(&a).is_none());
    }

    #[tokio::test]
    async fn panicking_hook_removes_the_member() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let hooks = CountingDisconnects {
            panic_on_rate_check: true,
            ..CountingDisconnects::default()
        };
        let a = ParticipantId::random();
        let (mut client, task) =
            Client::connect_until(&state, hooks.clone(), std::future::pending());
        client.join(a, None);
        client.room_status().await;

        client.mute(a);

        assert!(task.await.unwrap_err().is_panic());
        wait_for_cleanup(&state, &hooks).await;
    }

    fn p256_key() -> String {
        format!("B{}=", "A".repeat(86))
    }

    #[tokio::test]
    async fn relayed_e2ee_messages_carry_only_typed_fields() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, b) = (ParticipantId::random(), ParticipantId::random());
        let mut sender = Client::connect(&state, NoopHooks);
        sender.join(a, None);
        sender.room_status().await;
        let mut receiver = Client::connect(&state, NoopHooks);
        receiver.join(b, None);
        receiver.ready().await;

        let padding = "x".repeat(32 * 1024);
        for body in [
            format!(r#""type":"e2ee_public_key","public_key":"{}""#, p256_key()),
            r#""type":"e2ee_key_rotation","key_id":2"#.to_owned(),
            format!(r#""type":"e2ee_sender_key","to":"{b}","encrypted_key":"AAAA","key_id":2"#),
        ] {
            sender
                .input
                .send(format!(
                    r#"{{{body},"from":"{a}","room_id":"room","padding":"{padding}"}}"#
                ))
                .unwrap();
        }

        let mut kinds = Vec::new();
        while kinds.len() < 3 {
            let raw =
                tokio::time::timeout(std::time::Duration::from_secs(2), receiver.output.recv())
                    .await
                    .expect("timeout")
                    .expect("closed");
            let msg: SdpMessage = serde_json::from_str(&raw).unwrap();
            if msg.kind().starts_with("e2ee_") {
                assert!(raw.len() < 512, "{} bytes relayed", raw.len());
                kinds.push(msg.kind());
            }
        }
        assert_eq!(
            kinds,
            ["e2ee_public_key", "e2ee_key_rotation", "e2ee_sender_key"]
        );
    }

    #[tokio::test]
    async fn oversized_e2ee_fields_are_refused() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, b) = (ParticipantId::random(), ParticipantId::random());
        let mut sender = Client::connect(&state, NoopHooks);
        sender.join(a, None);
        sender.room_status().await;
        let mut receiver = Client::connect(&state, NoopHooks);
        receiver.join(b, None);
        receiver.ready().await;
        let long = "A".repeat(MAX_E2EE_FIELD_BYTES + 1);

        for msg in [
            SdpMessage::E2eePublicKey {
                from: a,
                room_id: "room".to_owned(),
                public_key: p256_key(),
                identity_key: None,
                signature: Some(long.clone()),
            },
            SdpMessage::E2eeSenderKey {
                from: a,
                to: b,
                room_id: "room".to_owned(),
                encrypted_key: long.clone(),
                key_id: 1,
            },
        ] {
            sender
                .input
                .send(serde_json::to_string(&msg).unwrap())
                .unwrap();
            assert_eq!(error_code(&mut sender).await, 400);
        }
        let relayed = drain(&mut receiver, std::time::Duration::from_millis(100)).await;
        assert!(relayed.iter().all(|m| !m.kind().starts_with("e2ee_")));
    }

    #[tokio::test]
    async fn video_subscription_is_bound_to_the_connection_and_bounded() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, b) = (ParticipantId::random(), ParticipantId::random());
        let mut sender = Client::connect(&state, NoopHooks);
        sender.join(a, None);
        sender.room_status().await;
        let mut other = Client::connect(&state, NoopHooks);
        other.join(b, None);
        other.ready().await;

        let spoofed = SdpMessage::VideoSubscription {
            from: b,
            room_id: "room".to_owned(),
            paused: vec![],
        };
        sender
            .input
            .send(serde_json::to_string(&spoofed).unwrap())
            .unwrap();
        let oversized = SdpMessage::VideoSubscription {
            from: a,
            room_id: "room".to_owned(),
            paused: (0..=MAX_PAUSED_SOURCES)
                .map(|_| ParticipantId::random())
                .collect(),
        };
        sender
            .input
            .send(serde_json::to_string(&oversized).unwrap())
            .unwrap();
        assert_eq!(error_code(&mut sender).await, 400);
        let relayed = drain(&mut other, std::time::Duration::from_millis(100)).await;
        assert!(relayed.iter().all(|m| m.kind() != "video_subscription"));
    }

    struct StalledRateCheck;

    impl SignalingHooks for StalledRateCheck {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        async fn on_rate_check(&self, _pid: ParticipantId) -> bool {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn stalled_rate_check_does_not_hide_shutdown() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (mut client, task) = Client::connect_until(&state, StalledRateCheck, async {
            let _ = stop_rx.await;
        });
        client.join(a, None);
        client.room_status().await;
        client.mute(a);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        stop_tx.send(()).unwrap();

        assert_eq!(error_code(&mut client).await, 503);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("connection still waiting on the hook")
            .unwrap();
        assert!(state.read().await.room("room").is_none());
    }

    #[tokio::test]
    async fn stalled_rate_check_does_not_hide_a_kick() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let mut client = Client::connect(&state, StalledRateCheck);
        client.join(a, None);
        client.room_status().await;
        client.mute(a);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert!(state.write().await.evict(&a, "room", Eviction::Kicked));

        assert_eq!(error_code(&mut client).await, 403);
        assert!(closed(&mut client).await);
    }

    #[tokio::test]
    async fn late_join_from_a_superseded_connection_keeps_the_live_one() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let (old_sink, mut old_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (live_sink, _live_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let join = SdpMessage::Join {
            participant: a,
            room_id: "room".to_owned(),
            display_name: None,
            token: None,
            protocol: None,
        };
        let raw = serde_json::to_string(&join).unwrap();
        {
            let mut st = state.write().await;
            let (old_superseded, _) = oneshot::channel();
            assert!(st.claim_connection(a, 1, &old_sink, false, old_superseded));
            let (superseded, _) = oneshot::channel();
            assert!(st.claim_connection(a, 2, &live_sink, false, superseded));
        }
        dispatch(&join, &raw, a, Role::Member, &live_sink, &state, 10, 10).await;

        dispatch(&join, &raw, a, Role::Member, &old_sink, &state, 10, 10).await;

        let st = state.read().await;
        let member = st.room("room").and_then(|r| r.get(&a)).expect("member");
        assert!(member.sink.same_channel(&live_sink));
        assert!(st.sink(&a).is_some_and(|s| s.same_channel(&live_sink)));
        let refused = std::iter::from_fn(|| old_rx.try_recv().ok())
            .filter_map(|raw| serde_json::from_str(&raw).ok())
            .any(|msg| matches!(msg, SdpMessage::Error { code: 409, .. }));
        assert!(refused);
    }

    #[test]
    fn evict_ignores_a_ghost_membership_from_an_older_connection() {
        let mut st = SignalingState::new();
        let a = ParticipantId::random();
        let (old_sink, old_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (old_superseded, _old_superseded_rx) = oneshot::channel();
        assert!(st.claim_connection(a, 1, &old_sink, false, old_superseded));
        st.join(a, "a", old_sink, None, Role::Member);

        let (live_sink, _live_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let (superseded, mut superseded_rx) = oneshot::channel();
        assert!(st.claim_connection(a, 2, &live_sink, false, superseded));
        st.join(a, "b", live_sink, None, Role::Member);
        drop(old_rx);

        assert!(!st.evict(&a, "a", Eviction::Kicked));
        assert_eq!(st.close_room("a"), 0);
        assert!(superseded_rx.try_recv().is_err());
        assert!(st.evict(&a, "b", Eviction::Kicked));
        assert!(matches!(superseded_rx.try_recv(), Ok(Eviction::Kicked)));
    }

    async fn drain(client: &mut Client, window: std::time::Duration) -> Vec<SdpMessage> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + window;
        while let Ok(Some(raw)) = tokio::time::timeout_at(deadline, client.output.recv()).await {
            out.push(serde_json::from_str(&raw).unwrap());
        }
        out
    }

    async fn flood_room(hooks: impl SignalingHooks + Clone) -> (usize, usize) {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a = ParticipantId::random();
        let b = ParticipantId::random();
        let mut sender = Client::connect(&state, hooks.clone());
        sender.join(a, None);
        sender.room_status().await;
        let mut watcher = Client::connect(&state, hooks);
        watcher.join(b, None);
        watcher.room_status().await;
        drain(&mut sender, std::time::Duration::from_millis(50)).await;
        drain(&mut watcher, std::time::Duration::from_millis(50)).await;

        for _ in 0..100 {
            sender.input.send("not json".to_owned()).unwrap();
        }
        let mute = serde_json::to_string(&SdpMessage::MuteVideo {
            from: a,
            room_id: "room".to_owned(),
        })
        .unwrap();
        for _ in 0..400 {
            sender.input.send(mute.clone()).unwrap();
        }

        let window = std::time::Duration::from_millis(300);
        let (sent, seen) = tokio::join!(drain(&mut sender, window), drain(&mut watcher, window));
        let limited = sent
            .iter()
            .filter(|m| matches!(m, SdpMessage::Error { code: 429, .. }))
            .count();
        let statuses = seen
            .iter()
            .filter(|m| matches!(m, SdpMessage::RoomStatus { .. }))
            .count();
        (limited, statuses)
    }

    #[derive(Clone)]
    struct Unlimited;

    impl SignalingHooks for Unlimited {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        fn rate_limit(&self) -> Option<RateLimit> {
            None
        }
    }

    #[tokio::test]
    async fn default_rate_limit_bounds_a_flood() {
        let (limited, statuses) = flood_room(NoopHooks).await;
        assert_eq!(limited, 1);
        assert!(statuses <= 110, "{statuses}");
    }

    #[tokio::test]
    async fn rate_limit_can_be_turned_off() {
        let (limited, statuses) = flood_room(Unlimited).await;
        assert_eq!(limited, 0);
        assert!(statuses >= 400, "{statuses}");
    }

    struct RejectingHooks;

    impl SignalingHooks for RejectingHooks {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        async fn on_authenticate(
            &self,
            _claimed: ParticipantId,
            _room_id: &str,
            _token: Option<&str>,
            _context: &crate::signaling::transport::ConnectionContext,
        ) -> Result<Admission, String> {
            Err("token rejected: InvalidSignature kid=internal-key-7".to_owned())
        }
    }

    #[tokio::test]
    async fn auth_rejection_sends_a_fixed_message() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let mut client = Client::connect(&state, RejectingHooks);
        client.join(ParticipantId::random(), None);
        match client.next().await {
            SdpMessage::Error { code, message } => {
                assert_eq!(code, 401);
                assert_eq!(message, "unauthorized");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn clip_caps_client_text_on_a_char_boundary() {
        let long = "é".repeat(CLIENT_TEXT_LOG_CAP);
        let clipped = clip(&long);
        assert!(clipped.len() <= CLIENT_TEXT_LOG_CAP);
        assert!(long.starts_with(clipped));
        assert_eq!(clip("short"), "short");
    }

    #[test]
    fn token_bucket_refills_over_time() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(RateLimit::new(2, 10), start);
        assert!(bucket.take(start));
        assert!(bucket.take(start));
        assert!(!bucket.take(start));
        assert!(bucket.take(start + std::time::Duration::from_millis(100)));
        assert!(!bucket.take(start + std::time::Duration::from_millis(100)));
    }
}
