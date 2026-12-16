use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::domain::ParticipantId;
use crate::sfu::counters::Counters;
use crate::sfu::speaker::RoomSpeakers;
use crate::sfu::tap::{tap_audio, RoomTap};
use crate::signaling::engine::WsSink;
use crate::signaling::SdpMessage;
use bytes::Bytes;
use dashmap::DashMap;
use str0m::change::SdpOffer;
use str0m::media::{MediaKind, Mid};
use str0m::net::Protocol;
use str0m::rtp::ExtensionValues;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::{debug, info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeRequester {
    Server(ParticipantId),
    Client(ParticipantId),
}

pub enum PeerCmd {
    UdpPacket {
        data: Vec<u8>,
        source: SocketAddr,
    },
    IceCandidate(Candidate),
    Media(ForwardedMedia),
    RequestKeyframe {
        from: KeyframeRequester,
    },
    RenegotiationOffer {
        sdp: String,
        reply_tx: oneshot::Sender<String>,
    },
    ScreenShareActive(bool),
    /// Notify this peer's media task that it has been muted/unmuted.
    SetMuted(bool),
    /// Notify this peer that a remote peer changed mute state.
    PeerMuteChanged {
        pid: ParticipantId,
        muted: bool,
    },
    /// Notify this peer's media task about the current remote peer count.
    PeerCountChanged {
        remote_peer_count: usize,
    },
    /// A remote peer left — clear its stale source slot so a reconnect
    /// gets a fresh slot with correct MIDs.
    PeerLeft {
        pid: ParticipantId,
    },
    /// A remote peer stopped screen sharing — clear its screen_mid in our
    /// source slot so a subsequent share re-triggers the gained_screen_mid
    /// → screen_share_routed path.
    SourceScreenStopped {
        pid: ParticipantId,
    },
    SetPausedSources(std::collections::HashSet<ParticipantId>),
}

pub struct ForwardedMedia {
    pub seq_no: u64,
    pub time: u32,
    pub marker: bool,
    pub payload: Bytes,
    pub is_audio: bool,
    pub is_screen: bool,
    pub source_pid: ParticipantId,
    pub wallclock: Instant,
    pub ext_vals: Arc<ExtensionValues>,
}

pub struct SourceSlot {
    audio_mid: Mid,
    video_mid: Mid,
    screen_mid: Option<Mid>,
    audio_tx_seq: u64,
    video_tx_seq: u64,
    screen_tx_seq: u64,
    audio_seq_offset: Option<i64>,
    video_seq_offset: Option<i64>,
    screen_seq_offset: Option<i64>,
    audio_pt: u8,
    video_pt: u8,
}

#[derive(Clone)]
pub struct SfuPeer {
    pub cmd_tx: mpsc::UnboundedSender<PeerCmd>,
    pub ws_tx: WsSink,
    /// Monotonic generation set when the media task is spawned.
    /// Used to avoid removing a replacement entry on task exit.
    pub gen: u64,
    /// Count of audio packets currently enqueued but not yet processed.
    /// Used to gate audio forwarding without affecting control commands or video.
    pub audio_inflight: Arc<AtomicUsize>,
    /// Count of video (and screen-share) packets currently enqueued but not yet processed.
    /// Used to gate video forwarding without affecting control commands or audio.
    pub video_inflight: Arc<AtomicUsize>,
    pub udp_inflight: Arc<AtomicUsize>,
}

pub type Peers = Arc<RwLock<HashMap<ParticipantId, SfuPeer>>>;

/// Routing state shared by the UDP reader and the media tasks. The reader
/// reads it once per datagram; it is written only when a route or an ICE
/// session changes.
#[derive(Default)]
pub struct Routes {
    /// Remote address → media task, for datagrams from a known source.
    by_addr: DashMap<SocketAddr, RouteOwner>,
    /// Local ICE ufrag → media task, for STUN from a source without a route.
    by_ufrag: DashMap<Arc<str>, RouteOwner>,
}

pub type RouteTable = Arc<Routes>;

/// The media task a route or an ICE ufrag belongs to. The generation tells
/// a task apart from the one that replaces it for the same participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RouteOwner {
    pid: ParticipantId,
    gen: u64,
}

impl Routes {
    pub(crate) fn participant_at(&self, source: &SocketAddr) -> Option<ParticipantId> {
        self.by_addr.get(source).map(|owner| owner.pid)
    }

    fn owner_at(&self, source: &SocketAddr) -> Option<RouteOwner> {
        self.by_addr.get(source).map(|owner| *owner)
    }

    fn claim(&self, source: SocketAddr, owner: RouteOwner) {
        self.by_addr.insert(source, owner);
    }

    fn release(&self, source: &SocketAddr, owner: RouteOwner) {
        self.by_addr.remove_if(source, |_, held| *held == owner);
    }

    pub(crate) fn remove_participant(&self, pid: ParticipantId) {
        self.by_addr.retain(|_, owner| owner.pid != pid);
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, source: SocketAddr, pid: ParticipantId) {
        self.claim(source, RouteOwner { pid, gen: 0 });
    }

    #[cfg(test)]
    fn routes_of(&self, pid: ParticipantId) -> usize {
        self.by_addr.iter().filter(|r| r.value().pid == pid).count()
    }

    fn ufrag_owner(&self, ufrag: &[u8]) -> Option<RouteOwner> {
        let ufrag = std::str::from_utf8(ufrag).ok()?;
        self.by_ufrag.get(ufrag).map(|owner| *owner)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, source: &SocketAddr) -> bool {
        self.by_addr.contains_key(source)
    }

    #[cfg(test)]
    pub(crate) fn ufrag_count(&self) -> usize {
        self.by_ufrag.len()
    }
}

/// The entry of one media task in the ufrag index. It is created with the
/// task's `Rtc`, follows the local ufrag across ICE restarts and leaves the
/// index when the task ends, whether it returns, panics or is aborted.
pub(crate) struct UfragRegistration {
    routes: RouteTable,
    owner: RouteOwner,
    current: Arc<str>,
}

impl UfragRegistration {
    pub(crate) fn new(routes: &RouteTable, rtc: &mut Rtc, pid: ParticipantId, gen: u64) -> Self {
        let registration = Self {
            routes: Arc::clone(routes),
            owner: RouteOwner { pid, gen },
            current: rtc.direct_api().local_ice_credentials().ufrag.into(),
        };
        registration.claim();
        registration
    }

    /// Re-reads the local ufrag, which a remote ICE restart replaces.
    /// Returns true when it changed.
    fn sync(&mut self, rtc: &mut Rtc) -> bool {
        let ufrag = rtc.direct_api().local_ice_credentials().ufrag;
        if *self.current == *ufrag {
            return false;
        }
        self.release();
        self.current = ufrag.into();
        self.claim();
        true
    }

    /// A ufrag is 4 random characters, so two live sessions can share one.
    /// The first keeps it; the other cannot be reached from a new address
    /// and ends on its path timeout, after which the client offers again.
    fn claim(&self) {
        use dashmap::mapref::entry::Entry;
        match self.routes.by_ufrag.entry(Arc::clone(&self.current)) {
            Entry::Vacant(entry) => {
                entry.insert(self.owner);
            }
            Entry::Occupied(entry) if *entry.get() != self.owner => {
                warn!(
                    participant = %self.owner.pid,
                    held_by = %entry.get().pid,
                    "local ICE ufrag already in use, STUN from new addresses will not reach this session"
                );
            }
            Entry::Occupied(_) => {}
        }
    }

    fn release(&self) {
        self.routes
            .by_ufrag
            .remove_if(&*self.current, |_, owner| *owner == self.owner);
    }
}

impl Drop for UfragRegistration {
    fn drop(&mut self) {
        self.release();
    }
}

/// Source addresses one participant can be routed from at the same time.
/// A client uses one per candidate pair that reached the server: a few at
/// connection time, one more for each network switch or NAT rebinding.
const MAX_ROUTES_PER_PARTICIPANT: usize = 16;

/// A participant at its cap gives the route that has been silent the longest
/// to a new source, provided it has been silent for this long. A path that
/// still carries packets is never taken away.
const ROUTE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Routes a participant may replace between two ICE restarts. str0m keeps a
/// remote candidate for every source it has answered until an ICE restart
/// flushes them, so this is what bounds its candidate list.
const MAX_ROUTE_REPLACEMENTS: u32 = 64;

/// The routes of one media task. Only this task adds or removes them, so the
/// per-packet lookup needs no lock; they leave the shared table with the task.
struct SourceRoutes {
    table: RouteTable,
    owner: RouteOwner,
    live: Vec<(SocketAddr, Instant)>,
    replacements_left: u32,
    /// Datagrams refused since the cap started to refuse new sources.
    refused: Option<u64>,
}

impl SourceRoutes {
    fn new(table: RouteTable, pid: ParticipantId, gen: u64) -> Self {
        Self {
            table,
            owner: RouteOwner { pid, gen },
            live: Vec::with_capacity(MAX_ROUTES_PER_PARTICIPANT),
            replacements_left: MAX_ROUTE_REPLACEMENTS,
            refused: None,
        }
    }

    /// Whether a datagram the `Rtc` accepts may be handed to it. A refused
    /// source must not reach str0m, which would add a peer-reflexive
    /// candidate for it. `stun` tells a connectivity check from media.
    fn admit(&mut self, source: SocketAddr, now: Instant, stun: bool, counters: &Counters) -> bool {
        if let Some((_, seen)) = self.live.iter_mut().find(|(addr, _)| *addr == source) {
            *seen = now;
            // A route another task claimed is taken back on a connectivity
            // check, which is rare, rather than looked up for every packet.
            if stun && self.table.owner_at(&source) != Some(self.owner) {
                self.table.claim(source, self.owner);
            }
            return true;
        }

        if self.live.len() >= MAX_ROUTES_PER_PARTICIPANT {
            let Some(idle) = self.replaceable(now) else {
                self.refuse(counters);
                return false;
            };
            let (evicted, _) = self.live.swap_remove(idle);
            self.table.release(&evicted, self.owner);
            self.replacements_left -= 1;
            debug!(participant = %self.owner.pid, %evicted, "dropped idle UDP route");
        }
        self.live.push((source, now));
        self.table.claim(source, self.owner);
        info!(
            participant = %self.owner.pid,
            %source,
            routes = self.live.len(),
            "registered UDP route"
        );
        if let Some(refused) = self.refused.take() {
            info!(participant = %self.owner.pid, refused, "new UDP sources accepted again");
        }
        true
    }

    fn replaceable(&self, now: Instant) -> Option<usize> {
        if self.replacements_left == 0 {
            return None;
        }
        let (idle, (_, seen)) = self
            .live
            .iter()
            .enumerate()
            .min_by_key(|(_, (_, seen))| *seen)?;
        (now.saturating_duration_since(*seen) >= ROUTE_IDLE_TIMEOUT).then_some(idle)
    }

    fn refuse(&mut self, counters: &Counters) {
        counters.route_refused();
        match &mut self.refused {
            Some(refused) => *refused += 1,
            None => {
                self.refused = Some(1);
                warn!(
                    participant = %self.owner.pid,
                    routes = self.live.len(),
                    replacements_left = self.replacements_left,
                    "UDP route cap reached, datagrams from new sources are refused"
                );
            }
        }
    }

    /// An ICE restart empties str0m's candidate list.
    fn ice_restarted(&mut self) {
        self.replacements_left = MAX_ROUTE_REPLACEMENTS;
    }
}

impl Drop for SourceRoutes {
    fn drop(&mut self) {
        for (source, _) in &self.live {
            self.table.release(source, self.owner);
        }
    }
}

/// Max audio packets in flight per peer before new audio is dropped to bound
/// memory and isolate a slow/stalled consumer. Audio has a smaller cap so that
/// a video burst cannot starve audio (which lacks keyframe recovery).
const AUDIO_INFLIGHT_CAP: usize = 128;
/// Max video (and screen-share) packets in flight per peer before new video is
/// dropped. Larger cap to accommodate keyframe bursts without losing audio.
const VIDEO_INFLIGHT_CAP: usize = 512;

/// Try to reserve an in-flight media slot for a peer with the given cap.
/// Returns true and increments the counter if below the cap; returns false
/// (caller drops the packet) if at/over the cap.
fn try_reserve_media_slot(inflight: &AtomicUsize, cap: usize) -> bool {
    if inflight.load(Ordering::Relaxed) >= cap {
        return false;
    }
    inflight.fetch_add(1, Ordering::Relaxed);
    true
}

const DROP_KEYFRAME_INTERVAL: Duration = Duration::from_secs(1);

fn request_keyframe_after_drop(
    peers: &HashMap<ParticipantId, SfuPeer>,
    from: &ParticipantId,
    receiver: ParticipantId,
    last_request: &mut HashMap<ParticipantId, Instant>,
) {
    let now = Instant::now();
    if last_request
        .get(&receiver)
        .is_some_and(|at| now.duration_since(*at) < DROP_KEYFRAME_INTERVAL)
    {
        return;
    }
    if last_request.len() > peers.len() {
        last_request.retain(|id, _| peers.contains_key(id));
    }
    last_request.insert(receiver, now);
    if let Some(source) = peers.get(from) {
        let _ = source.cmd_tx.send(PeerCmd::RequestKeyframe {
            from: KeyframeRequester::Server(receiver),
        });
    }
}

fn fan_out(
    peers: &HashMap<ParticipantId, SfuPeer>,
    from: &ParticipantId,
    is_audio: bool,
    counters: &Counters,
    last_drop_keyframe: &mut HashMap<ParticipantId, Instant>,
    media: impl Fn() -> ForwardedMedia,
) {
    for (id, peer) in peers {
        if id == from {
            continue;
        }
        let (inflight, cap) = if is_audio {
            (&peer.audio_inflight, AUDIO_INFLIGHT_CAP)
        } else {
            (&peer.video_inflight, VIDEO_INFLIGHT_CAP)
        };
        if !try_reserve_media_slot(inflight, cap) {
            counters.dropped();
            if !is_audio {
                request_keyframe_after_drop(peers, from, *id, last_drop_keyframe);
            }
            continue;
        }
        if peer.cmd_tx.send(PeerCmd::Media(media())).is_ok() {
            counters.forwarded();
        }
    }
}

/// Maximum number of media packets buffered per source while awaiting renegotiation.
const MEDIA_BUFFER_CAP: usize = 500;

/// Buffered media older than this at flush time is dropped, to avoid replaying
/// a burst of stale audio/video after a slow renegotiation (a fresh keyframe is
/// requested right after the flush, so dropping stale video is safe).
const PENDING_MEDIA_MAX_AGE: Duration = Duration::from_millis(1000);

/// Whether a buffered packet captured at `wallclock` is too old to forward at `now`.
fn is_pending_media_stale(wallclock: Instant, now: Instant) -> bool {
    now.duration_since(wallclock) > PENDING_MEDIA_MAX_AGE
}

/// One outgoing stream of a source at a receiver. `Slot` stands for the
/// source as a whole while it has no mids at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Lane {
    Slot,
    Audio,
    Video,
    Screen,
}

impl Lane {
    fn of(media: &ForwardedMedia) -> Self {
        if media.is_audio {
            Lane::Audio
        } else if media.is_screen {
            Lane::Screen
        } else {
            Lane::Video
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropCause {
    NoSlot,
    NoTxStream(Mid),
    WriteFailed,
}

/// What a receiver did with one forwarded packet.
#[derive(Debug)]
enum Forwarded {
    Written,
    /// Screen media for a slot that has no screen mid yet.
    NoScreenMid,
    /// No free audio and video mid for the source.
    NoSlot,
    NoTxStream(Mid),
    WriteFailed(str0m::error::PacketError),
}

/// Streams one receiver cannot write, per source. A stream is logged when it
/// starts and when it stops losing packets; the packets in between are only
/// counted, so a receiver that never renegotiates cannot flood the log.
struct ForwardDrops {
    receiver: ParticipantId,
    streams: HashMap<(ParticipantId, Lane), (DropCause, u64)>,
}

impl ForwardDrops {
    fn new(receiver: ParticipantId) -> Self {
        Self {
            receiver,
            streams: HashMap::new(),
        }
    }

    /// Returns true when `cause` is a new state for this stream. `discarded`
    /// is false for a packet that was buffered instead of dropped.
    fn enter(
        &mut self,
        source: ParticipantId,
        lane: Lane,
        cause: DropCause,
        discarded: bool,
        counters: &Counters,
    ) -> bool {
        use std::collections::hash_map::Entry;
        let (changed, state) = match self.streams.entry((source, lane)) {
            Entry::Occupied(entry) => {
                let state = entry.into_mut();
                let changed = state.0 != cause;
                if changed {
                    *state = (cause, 0);
                }
                (changed, state)
            }
            Entry::Vacant(entry) => (true, entry.insert((cause, 0))),
        };
        if discarded {
            state.1 += 1;
            counters.unrouted();
        }
        changed
    }

    /// Ends the blocked state of a stream and returns how many packets it lost.
    fn leave(&mut self, source: ParticipantId, lane: Lane) -> Option<u64> {
        if self.streams.is_empty() {
            return None;
        }
        let (cause, dropped) = self.streams.remove(&(source, lane))?;
        info!(
            participant = %self.receiver,
            %source, ?lane, ?cause, dropped,
            "forwarding resumed"
        );
        Some(dropped)
    }

    /// Returns true when `source` was not known to lack a slot.
    fn no_slot(&mut self, source: ParticipantId, discarded: bool, counters: &Counters) -> bool {
        let entered = self.enter(source, Lane::Slot, DropCause::NoSlot, discarded, counters);
        if entered {
            warn!(
                participant = %self.receiver,
                %source,
                "no free mids for source, its media waits for a renegotiation"
            );
        }
        entered
    }

    /// Sources that have media for this receiver and no slot.
    fn slotless(&self) -> usize {
        self.streams
            .keys()
            .filter(|(_, lane)| *lane == Lane::Slot)
            .count()
    }

    fn has_slot(&mut self, source: ParticipantId) {
        self.leave(source, Lane::Slot);
    }

    fn record(&mut self, media: &ForwardedMedia, outcome: Forwarded, counters: &Counters) {
        let source = media.source_pid;
        let lane = Lane::of(media);
        match outcome {
            Forwarded::Written => {
                self.leave(source, lane);
            }
            Forwarded::NoScreenMid => {}
            Forwarded::NoSlot => {
                self.no_slot(source, true, counters);
            }
            Forwarded::NoTxStream(mid) => {
                if self.enter(source, lane, DropCause::NoTxStream(mid), true, counters) {
                    warn!(
                        participant = %self.receiver,
                        %source, ?lane, ?mid,
                        "no TX stream for mid, RTP dropped"
                    );
                }
            }
            Forwarded::WriteFailed(error) => {
                if self.enter(source, lane, DropCause::WriteFailed, true, counters) {
                    warn!(
                        participant = %self.receiver,
                        %source, ?lane, %error,
                        "write_rtp failed, RTP dropped"
                    );
                }
            }
        }
    }

    fn forget(&mut self, source: ParticipantId) {
        self.streams.retain(|(pid, _), _| *pid != source);
    }
}

/// How long a `request_renegotiation` may stay unanswered before the slots
/// it asked for are requested again.
const SLOT_REQUEST_RETRY: Duration = Duration::from_secs(10);

/// Slots asked from the client and not negotiated yet. The client adds
/// transceivers each time it receives `request_renegotiation`, so a missing
/// slot is asked once, however many packets find it missing, and again only
/// when no offer brought it within `SLOT_REQUEST_RETRY`.
#[derive(Default)]
struct SlotRequests {
    outstanding: u32,
    asked_at: Option<Instant>,
    /// The deficit may differ from the one last computed.
    stale: bool,
}

impl SlotRequests {
    fn deficit_changed(&mut self) {
        self.stale = true;
    }

    /// Whether the deficit is worth computing again.
    fn check_due(&self, now: Instant) -> bool {
        self.stale || self.expired(now)
    }

    fn expired(&self, now: Instant) -> bool {
        self.asked_at
            .is_some_and(|at| now.saturating_duration_since(at) >= SLOT_REQUEST_RETRY)
    }

    /// How many slots to ask for now, given how many are missing.
    fn ask(&mut self, deficit: u32, now: Instant) -> Option<u32> {
        self.stale = false;
        if self.expired(now) {
            self.outstanding = 0;
        }
        let needed = deficit.saturating_sub(self.outstanding);
        if needed == 0 {
            return None;
        }
        self.asked(needed, now);
        Some(needed)
    }

    /// Records slots requested for a deficit computed elsewhere.
    fn asked(&mut self, slots: u32, now: Instant) {
        self.outstanding += slots;
        self.asked_at = Some(now);
    }

    /// A renegotiation added `pairs` audio and video mids.
    fn renegotiated(&mut self, pairs: u32) {
        self.outstanding = self.outstanding.saturating_sub(pairs);
        if self.outstanding == 0 {
            self.asked_at = None;
        }
        self.stale = true;
    }
}

fn request_slots(ws_tx: &WsSink, room_id: &str, needed_slots: u32) {
    let msg = SdpMessage::RequestRenegotiation {
        room_id: room_id.to_owned(),
        needed_slots,
    };
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = ws_tx.send(json);
    }
}

// ── UDP reader (single socket, routed per peer) ─────────────────

const RECV_ERROR_PAUSE: Duration = Duration::from_millis(50);
const SAFETY_PLI_PERIOD: Duration = Duration::from_secs(30);
const SOURCE_KEYFRAME_RETRY_PERIOD: Duration = Duration::from_millis(250);
const SOURCE_KEYFRAME_RETRY_WINDOW: Duration = Duration::from_secs(3);
const CLIENT_KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);

const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(500);

fn keyframe_due(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|at| now.duration_since(at) < KEYFRAME_MIN_INTERVAL) {
        return false;
    }
    *last = Some(now);
    true
}

#[derive(Default)]
struct ClientKeyframeLimiter {
    last: HashMap<ParticipantId, Instant>,
}

impl ClientKeyframeLimiter {
    fn allow(&mut self, from: ParticipantId, now: Instant) -> bool {
        if self
            .last
            .get(&from)
            .is_some_and(|at| now.duration_since(*at) < CLIENT_KEYFRAME_INTERVAL)
        {
            return false;
        }
        self.last.insert(from, now);
        true
    }

    fn forget(&mut self, pid: &ParticipantId) {
        self.last.remove(pid);
    }
}

fn is_vp8_keyframe_start(payload: &[u8]) -> bool {
    let Some(&first) = payload.first() else {
        return false;
    };
    if first & 0x10 == 0 || first & 0x07 != 0 {
        return false;
    }
    let mut at = 1;
    if first & 0x80 != 0 {
        let Some(&ext) = payload.get(1) else {
            return false;
        };
        at = 2;
        if ext & 0x80 != 0 {
            let Some(&pic) = payload.get(at) else {
                return false;
            };
            at += if pic & 0x80 != 0 { 2 } else { 1 };
        }
        if ext & 0x40 != 0 {
            at += 1;
        }
        if ext & 0x30 != 0 {
            at += 1;
        }
    }
    payload.get(at).is_some_and(|header| header & 0x01 == 0)
}

fn request_source_keyframe(
    from: ParticipantId,
    peers: &HashMap<ParticipantId, SfuPeer>,
    slots: &HashMap<ParticipantId, SourceSlot>,
    mid: Mid,
) {
    let source = slots
        .iter()
        .find(|(_, slot)| slot.video_mid == mid || slot.screen_mid == Some(mid))
        .map(|(source, _)| source);
    if let Some(peer) = source.and_then(|source| peers.get(source)) {
        let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
            from: KeyframeRequester::Server(from),
        });
    }
}

pub(crate) fn periodic(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

async fn wake_at(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_HEADER_LEN: usize = 20;
const STUN_MAX_LEN: usize = 1500;

/// Whether a datagram is shaped like a STUN message (RFC 5389 header).
fn is_stun(data: &[u8]) -> bool {
    data.len() >= STUN_HEADER_LEN
        && data.len() <= STUN_MAX_LEN
        && data[0] & 0xC0 == 0
        && data[4..8] == STUN_MAGIC_COOKIE
}

const STUN_ATTR_USERNAME: u16 = 0x0006;
const UDP_INFLIGHT_CAP: usize = 1024;
const STUN_PER_SOURCE: u32 = 20;
const STUN_WINDOW: Duration = Duration::from_secs(1);
const STUN_SOURCES_CAP: usize = 4096;

fn stun_local_ufrag(data: &[u8]) -> Option<&[u8]> {
    let body = usize::from(u16::from_be_bytes(data.get(2..4)?.try_into().ok()?));
    let data = data.get(..STUN_HEADER_LEN + body)?;
    let mut at = STUN_HEADER_LEN;
    while at + 4 <= data.len() {
        let kind = u16::from_be_bytes([data[at], data[at + 1]]);
        let size = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
        let value = data.get(at + 4..at + 4 + size)?;
        if kind == STUN_ATTR_USERNAME {
            let colon = value.iter().position(|b| *b == b':')?;
            return Some(&value[..colon]);
        }
        at += 4 + size.next_multiple_of(4);
    }
    None
}

#[derive(Default)]
struct StunLimiter {
    sources: HashMap<SocketAddr, (Instant, u32)>,
    pruned_at: Option<Instant>,
}

impl StunLimiter {
    fn allow(&mut self, source: SocketAddr, now: Instant) -> bool {
        if self.sources.len() >= STUN_SOURCES_CAP && !self.sources.contains_key(&source) {
            self.make_room(now);
        }
        let (start, count) = self.sources.entry(source).or_insert((now, 0));
        if now.saturating_duration_since(*start) >= STUN_WINDOW {
            *start = now;
            *count = 0;
        }
        if *count >= STUN_PER_SOURCE {
            return false;
        }
        *count += 1;
        true
    }

    fn make_room(&mut self, now: Instant) {
        if !self
            .pruned_at
            .is_some_and(|t| now.saturating_duration_since(t) < STUN_WINDOW)
        {
            self.pruned_at = Some(now);
            self.sources
                .retain(|_, (start, _)| now.saturating_duration_since(*start) < STUN_WINDOW);
        }
        if self.sources.len() >= STUN_SOURCES_CAP {
            if let Some(evicted) = self.sources.keys().next().copied() {
                self.sources.remove(&evicted);
            }
        }
    }
}

pub(crate) fn send_datagram(
    socket: &UdpSocket,
    counters: &Counters,
    contents: &[u8],
    destination: SocketAddr,
) {
    if socket.try_send_to(contents, destination).is_err() {
        counters.send_error();
    }
}

/// Where a datagram goes: the participant and, when the source was matched
/// by ufrag, the media task generation that owns that ufrag.
fn route_datagram(
    routes: &Routes,
    limiter: &mut StunLimiter,
    data: &[u8],
    source: SocketAddr,
) -> Option<(ParticipantId, Option<u64>)> {
    if let Some(pid) = routes.participant_at(&source) {
        return Some((pid, None));
    }
    // An unknown source costs nothing beyond its own rate limit: the limiter
    // runs before the username is parsed and before any shared state is read.
    if !is_stun(data) || !limiter.allow(source, Instant::now()) {
        return None;
    }
    let owner = routes.ufrag_owner(stun_local_ufrag(data)?)?;
    Some((owner.pid, Some(owner.gen)))
}

pub async fn udp_reader(
    socket: Arc<UdpSocket>,
    peers: Peers,
    routes: RouteTable,
    counters: Arc<Counters>,
) {
    let mut buf = vec![0u8; 65535];
    let mut limiter = StunLimiter::default();
    let mut recv_errors: u32 = 0;
    loop {
        let (n, source) = match socket.recv_from(&mut buf).await {
            Ok(v) => {
                recv_errors = 0;
                v
            }
            Err(e) => {
                recv_errors += 1;
                if recv_errors == 1 {
                    warn!("UDP recv error: {e}");
                }
                if recv_errors > 1 {
                    tokio::time::sleep(RECV_ERROR_PAUSE).await;
                }
                continue;
            }
        };
        let data = &buf[..n];
        let Some((pid, gen)) = route_datagram(&routes, &mut limiter, data, source) else {
            continue;
        };

        let p = peers.read().await;
        let peer = p
            .get(&pid)
            .filter(|peer| gen.is_none_or(|gen| peer.gen == gen));
        if let Some(peer) = peer {
            if try_reserve_media_slot(&peer.udp_inflight, UDP_INFLIGHT_CAP) {
                let data = data.to_vec();
                if peer
                    .cmd_tx
                    .send(PeerCmd::UdpPacket { data, source })
                    .is_err()
                {
                    peer.udp_inflight.fetch_sub(1, Ordering::Relaxed);
                }
            } else {
                counters.datagram_dropped();
            }
        }
    }
}

// ── Media task (RTP mode) ───────────────────────────────────────────────

/// Why a media task ended. The variants that carry the participant's sink
/// ended on their own, so the participant is still connected and has to be
/// told to send a new offer.
pub(crate) enum MediaExit {
    /// The command queue closed: the peer was removed (leave, kick, shutdown)
    /// or replaced by a newer media task.
    Released,
    /// str0m ended the session, e.g. on a DTLS fingerprint mismatch.
    Closed(WsSink),
    PathLost(WsSink),
}

struct PathWatch {
    lost_at: Option<Instant>,
    limit: Duration,
}

impl PathWatch {
    fn new(now: Instant, limit: Duration) -> Self {
        Self {
            lost_at: Some(now),
            limit,
        }
    }

    fn observe(&mut self, state: IceConnectionState, now: Instant) {
        match state {
            IceConnectionState::Connected | IceConnectionState::Completed => self.lost_at = None,
            IceConnectionState::Disconnected => {
                self.lost_at.get_or_insert(now);
            }
            IceConnectionState::New | IceConnectionState::Checking => {}
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.lost_at.map(|t| t + self.limit)
    }

    fn is_dead(&self, now: Instant) -> bool {
        self.lost_at
            .is_some_and(|t| now.saturating_duration_since(t) >= self.limit)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_media(
    mut rtc: Rtc,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    pid: ParticipantId,
    mut cmd_rx: mpsc::UnboundedReceiver<PeerCmd>,
    audio_inflight: Arc<AtomicUsize>,
    video_inflight: Arc<AtomicUsize>,
    udp_inflight: Arc<AtomicUsize>,
    mut ice_ufrag: UfragRegistration,
    peers: Peers,
    routes: RouteTable,
    own_audio_pt: u8,
    own_video_pt: u8,
    initial_mids: Vec<(Mid, MediaKind)>,
    ws_tx: WsSink,
    room_id: String,
    my_gen: u64,
    tap: Arc<RoomTap>,
    path_timeout: Duration,
    speakers: Arc<RoomSpeakers>,
    counters: Arc<Counters>,
) -> MediaExit {
    let mut path = PathWatch::new(Instant::now(), path_timeout);
    let mut path_lost = false;
    let mut rtc_ended = false;
    let mut own_audio_mid: Option<Mid> = None;
    let mut own_video_mid: Option<Mid> = None;
    let mut own_screen_mid: Option<Mid> = None;
    let mut screen_share_active = false;
    // When true, the next new video mid from renegotiation is assigned as screen mid.
    let mut screen_share_pending = false;
    let mut muted = false;
    let mut muted_peers: std::collections::HashSet<ParticipantId> =
        std::collections::HashSet::new();
    let mut media_started = false;
    let mut ice_connected = false;
    let mut post_connect_pli_sent = false;
    let mut client_keyframes = ClientKeyframeLimiter::default();
    let mut last_remote_keyframe: Option<Instant> = None;
    let mut keyframe_mids: Vec<Mid> = Vec::new();

    let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
    let mut safety_pli_tick = periodic(SAFETY_PLI_PERIOD);
    let mut last_bwe_notify = Instant::now();
    let mut last_drop_keyframe: HashMap<ParticipantId, Instant> = HashMap::new();
    let mut paused_sources: std::collections::HashSet<ParticipantId> =
        std::collections::HashSet::new();
    let mut last_remote_peer_count: usize = 0;
    let mut source_keyframe_retry_tick = periodic(SOURCE_KEYFRAME_RETRY_PERIOD);
    let mut all_mids: Vec<(Mid, MediaKind)> = Vec::new();
    let mut rtp_rx_count: u64 = 0;
    let mut rtp_tx_count: u64 = 0;
    let mut pending_media: HashMap<ParticipantId, Vec<ForwardedMedia>> = HashMap::new();
    let mut forward_drops = ForwardDrops::new(pid);
    let mut slot_requests = SlotRequests::default();
    let mut source_routes = SourceRoutes::new(routes, pid, my_gen);
    let mut announced_slots: HashMap<ParticipantId, (Mid, Mid)> = HashMap::new();
    let mut source_keyframe_pending: HashMap<ParticipantId, Instant> = HashMap::new();
    // Track the high-water-mark sequence per mid so that when a source leaves
    // and another reuses the same mid, sequences continue monotonically.
    let mut mid_seq_watermark: HashMap<Mid, u64> = HashMap::new();

    // Process mids collected right after accept_offer (before ICE/DTLS).
    for (mid, kind) in &initial_mids {
        all_mids.push((*mid, *kind));
        match kind {
            MediaKind::Audio if own_audio_mid.is_none() => {
                own_audio_mid = Some(*mid);
            }
            MediaKind::Video if own_video_mid.is_none() => {
                own_video_mid = Some(*mid);
            }
            _ => {}
        }
    }
    info!(
        participant = %pid,
        ?own_audio_mid, ?own_video_mid, ?own_screen_mid,
        total_mids = all_mids.len(),
        "initial mids processed"
    );

    loop {
        let _ = rtc.handle_input(Input::Timeout(Instant::now()));

        let mut new_media = Vec::new();
        let timeout = drain_outputs(
            &mut rtc,
            &socket,
            &pid,
            &peers,
            own_audio_pt,
            own_audio_mid,
            own_video_mid,
            own_screen_mid,
            muted,
            &muted_peers,
            &mut rtp_rx_count,
            &mut new_media,
            &mut keyframe_mids,
            &mut ice_connected,
            &mut path,
            &ws_tx,
            &mut last_bwe_notify,
            &mut last_drop_keyframe,
            &speakers,
            &tap,
            &counters,
        )
        .await;

        if !keyframe_mids.is_empty() {
            let p = peers.read().await;
            for mid in keyframe_mids.drain(..) {
                request_source_keyframe(pid, &p, &source_slots, mid);
            }
        }

        // Process newly discovered media lines.
        for (mid, kind) in &new_media {
            if all_mids.iter().any(|(m, _)| m == mid) {
                continue;
            }
            all_mids.push((*mid, *kind));
            match kind {
                MediaKind::Audio if own_audio_mid.is_none() => {
                    own_audio_mid = Some(*mid);
                }
                MediaKind::Video if own_video_mid.is_none() => {
                    own_video_mid = Some(*mid);
                }
                _ => {}
            }
        }

        // Start media forwarding once we have own mids.
        if !media_started && own_audio_mid.is_some() && own_video_mid.is_some() {
            media_started = true;
            if let Some(mid) = own_video_mid {
                let mut api = rtc.direct_api();
                if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                    rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                    info!(participant = %pid, "requested initial keyframe (PLI)");
                }
            }
        }

        if ice_connected && media_started && !post_connect_pli_sent {
            post_connect_pli_sent = true;
            info!(participant = %pid, "post-connect keyframe request");
            if let Some(mid) = own_video_mid {
                let mut api = rtc.direct_api();
                if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                    rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                }
            }
            let now = Instant::now();
            let p = peers.read().await;
            for id in p.keys().filter(|id| **id != pid) {
                source_keyframe_pending.entry(*id).or_insert(now);
            }
        }

        if !rtc.is_alive() {
            debug!(participant = %pid, "rtc no longer alive");
            rtc_ended = true;
            break;
        }

        if path.is_dead(Instant::now()) {
            warn!(participant = %pid, "media path lost");
            path_lost = true;
            break;
        }

        let wake = timeout.into_iter().chain(path.deadline()).min();

        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(PeerCmd::UdpPacket { data, source }) => {
                        udp_inflight.fetch_sub(1, Ordering::Relaxed);
                        if let Ok(receive) = str0m::net::Receive::new(
                            Protocol::Udp, source, local_addr, &data,
                        ) {
                            let now = Instant::now();
                            let input = Input::Receive(now, receive);
                            if !rtc.accepts(&input)
                                || !source_routes.admit(source, now, is_stun(&data), &counters)
                            {
                                continue;
                            }
                            let _ = rtc.handle_input(input);
                        }
                    }
                    Some(PeerCmd::IceCandidate(cand)) => {
                        rtc.add_remote_candidate(cand);
                    }
                    Some(PeerCmd::Media(m)) => {
                        // Release the in-flight slot immediately — before any
                        // early continue — so every dequeued media packet
                        // decrements the counter exactly once.
                        if m.is_audio {
                            audio_inflight.fetch_sub(1, Ordering::Relaxed);
                        } else {
                            video_inflight.fetch_sub(1, Ordering::Relaxed);
                        }
                        // Skip audio from muted peers.
                        if m.is_audio && muted_peers.contains(&m.source_pid) {
                            continue;
                        }
                        if !m.is_audio && !m.is_screen && paused_sources.contains(&m.source_pid) {
                            continue;
                        }
                        // Capture whether slot existed BEFORE potential creation.
                        let had_slot = source_slots.contains_key(&m.source_pid);
                        if !had_slot && !peers.read().await.contains_key(&m.source_pid) {
                            continue;
                        }
                        let had_screen_mid = source_slots.get(&m.source_pid)
                            .and_then(|s| s.screen_mid).is_some();

                        // Check if slot exists or can be created.
                        let has_slot = had_slot
                            || get_or_create_slot(
                                m.source_pid, &mut source_slots,
                                &all_mids, own_audio_mid, own_video_mid, own_screen_mid, own_audio_pt, own_video_pt,
                                &mid_seq_watermark, m.is_screen,
                            ).is_some();

                        if !has_slot {
                            // Buffer media while waiting for renegotiation.
                            let buf = pending_media.entry(m.source_pid).or_default();
                            let buffered = buf.len() < MEDIA_BUFFER_CAP;
                            if forward_drops.no_slot(m.source_pid, !buffered, &counters) {
                                slot_requests.deficit_changed();
                            }
                            // The join-time count misses peers that joined
                            // together: the slots are asked where one is missing.
                            if slot_requests.check_due(m.wallclock) {
                                let own_count = 2 + usize::from(own_screen_mid.is_some());
                                let with_media = source_slots.len() + forward_drops.slotless();
                                let deficit = needs_renegotiation(
                                    &all_mids, own_count, &source_slots, with_media,
                                )
                                .unwrap_or(0);
                                if let Some(needed) = slot_requests.ask(deficit, m.wallclock) {
                                    request_slots(&ws_tx, &room_id, needed);
                                    info!(
                                        participant = %pid,
                                        needed,
                                        deficit,
                                        "requested renegotiation for sources without a slot"
                                    );
                                }
                            }
                            if buffered {
                                buf.push(m);
                            }
                            continue;
                        }
                        forward_drops.has_slot(m.source_pid);

                        let outcome = write_forwarded_rtp(
                            &mut rtc, &m, &mut source_slots, &mut rtp_tx_count,
                            &all_mids, own_audio_mid, own_video_mid, own_screen_mid, own_audio_pt, own_video_pt,
                            &mid_seq_watermark,
                        );
                        let written = matches!(outcome, Forwarded::Written);
                        forward_drops.record(&m, outcome, &counters);
                        if written && !m.is_audio && is_vp8_keyframe_start(&m.payload) {
                            source_keyframe_pending.remove(&m.source_pid);
                        }
                        // Request keyframe when we first create a slot OR
                        // when screen_mid was just set (initial keyframe was likely missed).
                        let created_new = !had_slot && source_slots.contains_key(&m.source_pid);
                        let gained_screen_mid = !had_screen_mid && source_slots.get(&m.source_pid)
                            .and_then(|s| s.screen_mid).is_some();
                        if created_new {
                            announce_slots(&source_slots, &mut announced_slots, &ws_tx, &room_id);
                        }
                        if created_new || gained_screen_mid {
                            info!(
                                participant = %pid,
                                source = %m.source_pid,
                                created_new, gained_screen_mid,
                                "requesting keyframe for new source"
                            );
                            let p = peers.read().await;
                            if let Some(peer) = p.get(&m.source_pid) {
                                let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
                                    from: KeyframeRequester::Server(pid),
                                });
                            }
                            source_keyframe_pending.insert(m.source_pid, Instant::now());

                            // Notify this receiver of the exact mid carrying the sharer's
                            // screen RTP, so the client doesn't have to guess.
                            if gained_screen_mid {
                                if let Some(s_mid) = source_slots
                                    .get(&m.source_pid)
                                    .and_then(|s| s.screen_mid)
                                {
                                    let routed = SdpMessage::ScreenShareRouted {
                                        from: m.source_pid,
                                        mid: format!("{s_mid}"),
                                        room_id: room_id.clone(),
                                    };
                                    if let Ok(json) = serde_json::to_string(&routed) {
                                        let _ = ws_tx.send(json);
                                    }
                                }
                            }
                        }
                    }
                    Some(PeerCmd::RequestKeyframe { from }) => {
                        let now = Instant::now();
                        if let KeyframeRequester::Client(requester) = from {
                            if !client_keyframes.allow(requester, now) {
                                continue;
                            }
                        }
                        if !keyframe_due(&mut last_remote_keyframe, now) {
                            continue;
                        }
                        if let Some(mid) = own_video_mid {
                            let mut api = rtc.direct_api();
                            if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                                rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                                info!(participant = %pid, "PLI requested by remote peer");
                            }
                        }
                        if let Some(mid) = own_screen_mid {
                            let mut api = rtc.direct_api();
                            if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                                rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                            }
                        }
                    }
                    Some(PeerCmd::RenegotiationOffer { sdp, reply_tx }) => {
                        let new_mids = handle_renegotiation(
                            &mut rtc, &socket, &pid, sdp,
                            reply_tx, &mut all_mids, &counters,
                        );
                        if ice_ufrag.sync(&mut rtc) {
                            source_routes.ice_restarted();
                        }
                        // Update own mids if needed.
                        for (mid, kind) in &new_mids {
                            match kind {
                                MediaKind::Audio if own_audio_mid.is_none() => {
                                    own_audio_mid = Some(*mid);
                                }
                                MediaKind::Video if own_video_mid.is_none() => {
                                    own_video_mid = Some(*mid);
                                }
                                // Screen share: if pending or active, assign new video mid as screen.
                                MediaKind::Video if (screen_share_pending || screen_share_active) && own_screen_mid.is_none() => {
                                    own_screen_mid = Some(*mid);
                                    screen_share_pending = false;
                                    info!(participant = %pid, ?mid, "screen share mid set from renegotiation");
                                }
                                _ => {}
                            }
                        }

                        let new_of = |wanted: MediaKind| {
                            new_mids.iter().filter(|(_, kind)| *kind == wanted).count()
                        };
                        let new_pairs = new_of(MediaKind::Audio).min(new_of(MediaKind::Video));
                        slot_requests.renegotiated(u32::try_from(new_pairs).unwrap_or(u32::MAX));

                        info!(
                            participant = %pid,
                            existing_slots = source_slots.len(),
                            new_mids = new_mids.len(),
                            total_mids = all_mids.len(),
                            "renegotiation complete — source slots preserved"
                        );

                        // Flush buffered media now that new mids are available.
                        if !pending_media.is_empty() {
                            let sources: Vec<ParticipantId> = pending_media.keys().copied().collect();
                            let mut flushed_count = 0usize;
                            let flush_now = Instant::now();
                            let mut stale_dropped = 0usize;
                            for source_pid in sources {
                                if let Some(buffered) = pending_media.remove(&source_pid) {
                                    for m in &buffered {
                                        if is_pending_media_stale(m.wallclock, flush_now) {
                                            stale_dropped += 1;
                                            counters.unrouted();
                                            continue;
                                        }
                                        let outcome = write_forwarded_rtp(
                                            &mut rtc, m, &mut source_slots, &mut rtp_tx_count,
                                            &all_mids, own_audio_mid, own_video_mid, own_screen_mid, own_audio_pt, own_video_pt,
                                            &mid_seq_watermark,
                                        );
                                        if matches!(outcome, Forwarded::Written) {
                                            flushed_count += 1;
                                        }
                                        forward_drops.record(m, outcome, &counters);
                                    }
                                    // Request keyframe for flushed source.
                                    if source_slots.contains_key(&source_pid) {
                                        forward_drops.has_slot(source_pid);
                                        let p = peers.read().await;
                                        if let Some(peer) = p.get(&source_pid) {
                                            let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
                                                from: KeyframeRequester::Server(pid),
                                            });
                                        }
                                    }
                                }
                            }
                            if stale_dropped > 0 {
                                info!(participant = %pid, stale_dropped, "dropped stale buffered media on flush");
                            }
                            if flushed_count > 0 {
                                info!(participant = %pid, flushed_count, "flushed buffered media after renegotiation");
                            }
                            announce_slots(&source_slots, &mut announced_slots, &ws_tx, &room_id);
                        }

                        for mid in [own_video_mid, own_screen_mid].into_iter().flatten() {
                            if new_mids.iter().any(|(new, _)| *new == mid) {
                                let mut api = rtc.direct_api();
                                if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                                    rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                                }
                            }
                        }
                    }
                    Some(PeerCmd::ScreenShareActive(active)) => {
                        screen_share_active = active;
                        if active {
                            if own_screen_mid.is_none() {
                                screen_share_pending = true;
                                info!(participant = %pid, "screen share pending — awaiting renegotiation");
                            }
                        } else {
                            own_screen_mid = None;
                            screen_share_pending = false;
                        }
                        info!(participant = %pid, active, ?own_screen_mid, "screen share state changed");
                    }
                    Some(PeerCmd::SetMuted(is_muted)) => {
                        muted = is_muted;
                        info!(participant = %pid, muted, "mute state changed");
                    }
                    Some(PeerCmd::PeerMuteChanged { pid: peer_pid, muted: is_muted }) => {
                        if is_muted {
                            muted_peers.insert(peer_pid);
                        } else {
                            muted_peers.remove(&peer_pid);
                        }
                        info!(participant = %pid, peer = %peer_pid, muted = is_muted, "peer mute state updated");
                    }
                    Some(PeerCmd::SetPausedSources(next)) => {
                        let resumed: Vec<ParticipantId> =
                            paused_sources.difference(&next).copied().collect();
                        paused_sources = next;
                        if !resumed.is_empty() {
                            let p = peers.read().await;
                            for source_pid in resumed {
                                if let Some(peer) = p.get(&source_pid) {
                                    let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
                                        from: KeyframeRequester::Server(pid),
                                    });
                                }
                                source_keyframe_pending.insert(source_pid, Instant::now());
                            }
                        }
                    }
                    Some(PeerCmd::PeerLeft { pid: left_pid }) => {
                        paused_sources.remove(&left_pid);
                        if let Some(slot) = source_slots.remove(&left_pid) {
                            // Preserve sequence watermarks so a new source reusing
                            // the same mid continues with monotonic seq numbers.
                            mid_seq_watermark.insert(slot.audio_mid, slot.audio_tx_seq);
                            mid_seq_watermark.insert(slot.video_mid, slot.video_tx_seq);
                            if let Some(sm) = slot.screen_mid {
                                mid_seq_watermark.insert(sm, slot.screen_tx_seq);
                            }
                            info!(
                                participant = %pid,
                                left = %left_pid,
                                ?slot.audio_mid, ?slot.video_mid,
                                audio_seq = slot.audio_tx_seq,
                                video_seq = slot.video_tx_seq,
                                "cleared source slot, saved seq watermarks"
                            );
                        }
                        pending_media.remove(&left_pid);
                        forward_drops.forget(left_pid);
                        announced_slots.remove(&left_pid);
                        muted_peers.remove(&left_pid);
                        source_keyframe_pending.remove(&left_pid);
                        client_keyframes.forget(&left_pid);
                    }
                    Some(PeerCmd::SourceScreenStopped { pid: source_pid }) => {
                        if let Some(slot) = source_slots.get_mut(&source_pid) {
                            if slot.screen_mid.is_some() {
                                slot.screen_mid = None;
                                slot.screen_seq_offset = None;
                                info!(source = %source_pid, "cleared screen_mid on source screen-share stop");
                            }
                        }
                    }
                    Some(PeerCmd::PeerCountChanged { remote_peer_count }) => {
                        let own_count = 2 + if own_screen_mid.is_some() { 1 } else { 0 };
                        if let Some(deficit) = needs_renegotiation(
                            &all_mids, own_count, &source_slots, remote_peer_count,
                        ) {
                            request_slots(&ws_tx, &room_id, deficit);
                            slot_requests.asked(deficit, Instant::now());
                            info!(
                                participant = %pid,
                                deficit,
                                remote_peer_count,
                                "requested renegotiation for more slots"
                            );
                        }
                        // When a new peer joins, force this peer's encoder to emit a
                        // fresh keyframe. The new peer's PLI request may arrive before
                        // its WebRTC is connected (so the resulting keyframe is dropped),
                        // and source_keyframe_pending only retries for 3 s. Without this,
                        // the first joiner's video can stay invisible to a late joiner.
                        if remote_peer_count > last_remote_peer_count
                            && media_started
                            && keyframe_due(&mut last_remote_keyframe, Instant::now())
                        {
                            if let Some(mid) = own_video_mid {
                                let mut api = rtc.direct_api();
                                if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                                    rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                                    info!(
                                        participant = %pid,
                                        remote_peer_count,
                                        "PLI on peer-count increase"
                                    );
                                }
                            }
                            if let Some(mid) = own_screen_mid {
                                let mut api = rtc.direct_api();
                                if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                                    rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                                }
                            }
                        }
                        last_remote_peer_count = remote_peer_count;
                    }
                    None => break,
                }
            }

            _ = wake_at(wake) => {}

            _ = safety_pli_tick.tick(), if media_started => {
                for mid in [own_video_mid, own_screen_mid].into_iter().flatten() {
                    let mut api = rtc.direct_api();
                    if let Some(rx) = api.stream_rx_by_mid(mid, None) {
                        rx.request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                    }
                }
            }

            _ = source_keyframe_retry_tick.tick(), if !source_keyframe_pending.is_empty() => {
                let p = peers.read().await;
                source_keyframe_pending.retain(|source_pid, since| {
                    if since.elapsed() < SOURCE_KEYFRAME_RETRY_WINDOW {
                        if let Some(peer) = p.get(source_pid) {
                            let _ = peer.cmd_tx.send(PeerCmd::RequestKeyframe {
                                from: KeyframeRequester::Server(pid),
                            });
                        }
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }

    // Only remove from the peers map if the entry still belongs to this
    // media task (same generation).  When a participant reconnects, the
    // HashMap is updated with a new SfuPeer that has a higher generation;
    // removing it here would destroy the replacement session.
    {
        let mut p = peers.write().await;
        if let Some(peer) = p.get(&pid) {
            if peer.gen == my_gen {
                p.remove(&pid);
            }
        }
    }
    info!(participant = %pid, "media task ended");
    if path_lost {
        MediaExit::PathLost(ws_tx)
    } else if rtc_ended {
        MediaExit::Closed(ws_tx)
    } else {
        MediaExit::Released
    }
}

/// Returns the list of newly discovered (mid, kind) pairs from renegotiation.
pub fn handle_renegotiation(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    pid: &ParticipantId,
    sdp: String,
    reply_tx: oneshot::Sender<String>,
    all_mids: &mut Vec<(Mid, MediaKind)>,
    counters: &Counters,
) -> Vec<(Mid, MediaKind)> {
    let sdp = patch_sdp_directions(&sdp);

    let offer = match SdpOffer::from_sdp_string(&sdp) {
        Ok(o) => o,
        Err(e) => {
            warn!(participant = %pid, "renegotiation bad SDP: {e}");
            let _ = reply_tx.send(String::new());
            return vec![];
        }
    };

    let answer = match rtc.sdp_api().accept_offer(offer) {
        Ok(a) => a,
        Err(e) => {
            warn!(participant = %pid, "renegotiation accept_offer failed: {e}");
            let _ = reply_tx.send(String::new());
            return vec![];
        }
    };

    let answer_sdp = answer.to_sdp_string();

    // Log answer directions for debugging.
    for line in answer_sdp.lines() {
        if line.starts_with("m=")
            || line.starts_with("a=sendrecv")
            || line.starts_with("a=recvonly")
            || line.starts_with("a=sendonly")
            || line.starts_with("a=inactive")
        {
            debug!(participant = %pid, "renegotiation answer: {line}");
        }
    }

    // Parse mids from the SDP answer (don't wait for MediaAdded events).
    let sdp_mids = parse_mids_from_sdp(&answer_sdp);
    let mut new_mids: Vec<(Mid, MediaKind)> = Vec::new();
    for (mid, kind) in &sdp_mids {
        if !all_mids.iter().any(|(m, _)| m == mid) {
            all_mids.push((*mid, *kind));
            new_mids.push((*mid, *kind));
            info!(participant = %pid, ?mid, ?kind, "renegotiation: new mid from SDP");
        }
    }

    // Drain any pending Transmit events.
    loop {
        match rtc.poll_output() {
            Ok(Output::Transmit(t)) => {
                send_datagram(socket, counters, &t.contents, t.destination);
            }
            Ok(Output::Event(_)) => {}
            Ok(Output::Timeout(_)) => break,
            Err(_) => break,
        }
    }

    let _ = reply_tx.send(answer_sdp);
    new_mids
}

#[allow(clippy::too_many_arguments)]
async fn drain_outputs(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    pid: &ParticipantId,
    peers: &Peers,
    own_audio_pt: u8,
    _own_audio_mid: Option<Mid>,
    _own_video_mid: Option<Mid>,
    own_screen_mid: Option<Mid>,
    muted: bool,
    _muted_peers: &std::collections::HashSet<ParticipantId>,
    rtp_rx_count: &mut u64,
    new_media: &mut Vec<(Mid, MediaKind)>,
    keyframe_mids: &mut Vec<Mid>,
    ice_connected: &mut bool,
    path: &mut PathWatch,
    ws_tx: &WsSink,
    last_bwe_notify: &mut Instant,
    last_drop_keyframe: &mut HashMap<ParticipantId, Instant>,
    speakers: &RoomSpeakers,
    tap: &RoomTap,
    counters: &Counters,
) -> Option<Instant> {
    // Resolve screen share SSRC from own_screen_mid via str0m's stream mapping.
    // This is the authoritative source — no heuristic needed.
    let screen_ssrc: Option<u32> = own_screen_mid.and_then(|mid| {
        let mut api = rtc.direct_api();
        api.stream_rx_by_mid(mid, None).map(|rx| *rx.ssrc())
    });

    loop {
        match rtc.poll_output() {
            Ok(Output::Transmit(t)) => {
                send_datagram(socket, counters, &t.contents, t.destination);
            }
            Ok(Output::Event(event)) => match event {
                Event::Connected => {
                    *ice_connected = true;
                    info!(participant = %pid, "WebRTC CONNECTED");
                }
                Event::MediaAdded(m) => {
                    info!(participant = %pid, mid = ?m.mid, kind = ?m.kind, "media added (drain)");
                    new_media.push((m.mid, m.kind));
                }
                Event::RtpPacket(pkt) => {
                    *rtp_rx_count += 1;
                    counters.received();
                    let is_audio = *pkt.header.payload_type == own_audio_pt;

                    // If this peer is muted, skip forwarding audio entirely.
                    if is_audio && muted {
                        continue;
                    }

                    // Determine screen share by comparing SSRC against the
                    // screen mid's known SSRC (resolved from str0m).
                    let ssrc_raw: u32 = *pkt.header.ssrc;
                    let is_screen = !is_audio && (screen_ssrc == Some(ssrc_raw));

                    if *rtp_rx_count <= 5 || (*rtp_rx_count).is_multiple_of(500) {
                        info!(
                            participant = %pid,
                            pt = *pkt.header.payload_type,
                            is_audio,
                            is_screen,
                            marker = pkt.header.marker,
                            len = pkt.payload.len(),
                            total = *rtp_rx_count,
                            "RTP packet received from browser"
                        );
                    }

                    if is_audio {
                        if let Some(level) = pkt.header.ext_vals.audio_level {
                            speakers.record(*pid, level);
                        }
                    }

                    let now = Instant::now();
                    let payload = Bytes::from(pkt.payload);
                    if is_audio
                        && tap_audio(tap, *pid, ssrc_raw, pkt.header.timestamp, &payload, now)
                    {
                        counters.recording_dropped();
                    }
                    let ext_vals = Arc::new(pkt.header.ext_vals.clone());
                    let p = peers.read().await;
                    fan_out(&p, pid, is_audio, counters, last_drop_keyframe, || {
                        ForwardedMedia {
                            seq_no: (*pkt.seq_no),
                            time: pkt.header.timestamp,
                            marker: pkt.header.marker,
                            payload: payload.clone(),
                            is_audio,
                            is_screen,
                            source_pid: *pid,
                            wallclock: now,
                            ext_vals: Arc::clone(&ext_vals),
                        }
                    });
                }
                Event::EgressBitrateEstimate(bwe) => {
                    let bitrate_bps = match &bwe {
                        str0m::bwe::BweKind::Twcc(b) | str0m::bwe::BweKind::Remb(_, b) => {
                            b.as_u64()
                        }
                    };
                    info!(participant = %pid, bitrate_bps, "BWE estimate");
                    if last_bwe_notify.elapsed() >= Duration::from_secs(2) {
                        *last_bwe_notify = Instant::now();
                        let msg = SdpMessage::BweUpdate {
                            max_bitrate_bps: bitrate_bps,
                        };
                        if let Ok(json) = serde_json::to_string(&msg) {
                            let _ = ws_tx.send(json);
                        }
                    }
                }
                Event::KeyframeRequest(req) => {
                    keyframe_mids.push(req.mid);
                }
                Event::IceConnectionStateChange(state) => {
                    debug!(participant = %pid, ?state, "ICE state");
                    path.observe(state, Instant::now());
                    if matches!(
                        state,
                        IceConnectionState::Checking | IceConnectionState::New
                    ) {
                        *ice_connected = false;
                    }
                }
                _ => {}
            },
            Ok(Output::Timeout(t)) => return Some(t),
            Err(e) => {
                debug!("poll_output error: {e}");
                return None;
            }
        }
    }
}

/// Determines whether a renegotiation is needed to accommodate the given remote peer count.
///
/// Returns `Some(deficit)` if more slots are needed, `None` otherwise.
pub fn needs_renegotiation(
    all_mids: &[(Mid, MediaKind)],
    own_count: usize,
    slots: &HashMap<ParticipantId, SourceSlot>,
    remote_peer_count: usize,
) -> Option<u32> {
    if remote_peer_count == 0 {
        return None;
    }

    // Count mids already used by existing slots.
    let used_mids: std::collections::HashSet<Mid> = slots
        .values()
        .flat_map(|s| {
            let mut v = vec![s.audio_mid, s.video_mid];
            if let Some(sm) = s.screen_mid {
                v.push(sm);
            }
            v
        })
        .collect();

    // Count free audio and video mids (excluding own mids).
    let free_audio = all_mids
        .iter()
        .filter(|(mid, kind)| matches!(kind, MediaKind::Audio) && !used_mids.contains(mid))
        .count()
        .saturating_sub(own_count.min(1)); // subtract 1 for own audio

    let free_video = all_mids
        .iter()
        .filter(|(mid, kind)| matches!(kind, MediaKind::Video) && !used_mids.contains(mid))
        .count()
        .saturating_sub(own_count.saturating_sub(1)); // subtract own video (+ screen if present)

    // Available slots = min of free audio and free video pairs.
    let slots_available = free_audio.min(free_video);
    // Peers that still need a slot.
    let peers_without_slot = remote_peer_count.saturating_sub(slots.len());

    if peers_without_slot > slots_available {
        Some((peers_without_slot - slots_available) as u32)
    } else {
        None
    }
}

/// Sends `source_routed` for every slot whose mids the client has not been told yet.
fn announce_slots(
    source_slots: &HashMap<ParticipantId, SourceSlot>,
    announced: &mut HashMap<ParticipantId, (Mid, Mid)>,
    ws_tx: &WsSink,
    room_id: &str,
) {
    announced.retain(|source, _| source_slots.contains_key(source));
    for (source, slot) in source_slots {
        let mids = (slot.audio_mid, slot.video_mid);
        if announced.get(source) == Some(&mids) {
            continue;
        }
        let msg = SdpMessage::SourceRouted {
            from: *source,
            room_id: room_id.to_owned(),
            audio_mid: slot.audio_mid.to_string(),
            video_mid: slot.video_mid.to_string(),
        };
        if let Ok(json) = serde_json::to_string(&msg) {
            if ws_tx.send(json) {
                announced.insert(*source, mids);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn get_or_create_slot<'a>(
    source_pid: ParticipantId,
    source_slots: &'a mut HashMap<ParticipantId, SourceSlot>,
    all_mids: &[(Mid, MediaKind)],
    own_audio_mid: Option<Mid>,
    own_video_mid: Option<Mid>,
    own_screen_mid: Option<Mid>,
    own_audio_pt: u8,
    own_video_pt: u8,
    mid_seq_watermark: &HashMap<Mid, u64>,
    media_is_screen: bool,
) -> Option<&'a mut SourceSlot> {
    if source_slots.contains_key(&source_pid) {
        // Update screen_mid if it was previously None and a free video mid is now available,
        // but ONLY when the packet being forwarded is actual screen media. Assigning a
        // screen_mid for regular camera/audio packets would steal video mids out of pool
        // order, causing mid-assignment to diverge from the frontend's pre-allocated
        // transceiver pool and making new participants invisible to existing peers.
        let needs_screen = source_slots.get(&source_pid).unwrap().screen_mid.is_none();
        if media_is_screen && needs_screen {
            let used_mids: std::collections::HashSet<Mid> = source_slots
                .values()
                .flat_map(|s| {
                    let mut v = vec![s.audio_mid, s.video_mid];
                    if let Some(sm) = s.screen_mid {
                        v.push(sm);
                    }
                    v
                })
                .collect();
            let free_screen = all_mids.iter().find(|(mid, kind)| {
                matches!(kind, MediaKind::Video)
                    && Some(*mid) != own_video_mid
                    && Some(*mid) != own_screen_mid
                    && !used_mids.contains(mid)
            });
            if let Some((s_mid, _)) = free_screen {
                let s_mid = *s_mid;
                let slot = source_slots.get_mut(&source_pid).unwrap();
                slot.screen_mid = Some(s_mid);
                info!(source = %source_pid, screen_mid = ?s_mid, "updated slot with screen mid");
            }
        }
        return source_slots.get_mut(&source_pid);
    }

    // Collect mids already used by existing slots.
    let used_mids: std::collections::HashSet<Mid> = source_slots
        .values()
        .flat_map(|s| {
            let mut v = vec![s.audio_mid, s.video_mid];
            if let Some(sm) = s.screen_mid {
                v.push(sm);
            }
            v
        })
        .collect();

    // Find a free audio mid and a free video mid.
    let free_audio = all_mids.iter().find(|(mid, kind)| {
        matches!(kind, MediaKind::Audio) && Some(*mid) != own_audio_mid && !used_mids.contains(mid)
    });
    let free_video = all_mids.iter().find(|(mid, kind)| {
        matches!(kind, MediaKind::Video)
            && Some(*mid) != own_video_mid
            && Some(*mid) != own_screen_mid
            && !used_mids.contains(mid)
    });

    let (Some((a_mid, _)), Some((v_mid, _))) = (free_audio, free_video) else {
        return None;
    };
    let a_mid = *a_mid;
    let v_mid = *v_mid;

    // Don't pre-allocate screen_mid — assign lazily when screen share media
    // actually arrives. Pre-allocating steals video mids from the pool,
    // causing mid ordering to diverge from the frontend's pool assignment.
    let screen_mid: Option<Mid> = None;

    info!(
        source = %source_pid,
        ?a_mid, ?v_mid, ?screen_mid,
        "lazy-created source slot"
    );

    // Seed sequence counters from watermarks to maintain monotonicity
    // when a new source reuses a mid previously used by a departed peer.
    let audio_seq = mid_seq_watermark.get(&a_mid).copied().unwrap_or(0);
    let video_seq = mid_seq_watermark.get(&v_mid).copied().unwrap_or(0);

    source_slots.insert(
        source_pid,
        SourceSlot {
            audio_mid: a_mid,
            video_mid: v_mid,
            screen_mid,
            audio_tx_seq: audio_seq,
            video_tx_seq: video_seq,
            screen_tx_seq: 0,
            audio_seq_offset: None,
            video_seq_offset: None,
            screen_seq_offset: None,
            audio_pt: own_audio_pt,
            video_pt: own_video_pt,
        },
    );
    source_slots.get_mut(&source_pid)
}

/// Source sequence jump beyond which the mapping is re-based, e.g. when the
/// source restarted its stream.
const MAX_SEQ_JUMP: i64 = 3000;

/// Maps a source sequence number onto the receiver's stream with a fixed
/// offset, so gaps and reordering from the source stay visible downstream.
/// `next` is one past the highest number written so far on this stream.
fn map_seq(src: u64, next: &mut u64, offset: &mut Option<i64>) -> u64 {
    let src = src as i64;
    let expected = *next as i64;
    let current = match *offset {
        Some(o) if (src + o - expected).abs() <= MAX_SEQ_JUMP => o,
        _ => {
            let o = expected - src;
            *offset = Some(o);
            o
        }
    };
    let out = (src + current).max(0) as u64;
    if out >= *next {
        *next = out + 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn write_forwarded_rtp(
    rtc: &mut Rtc,
    media: &ForwardedMedia,
    source_slots: &mut HashMap<ParticipantId, SourceSlot>,
    rtp_tx_count: &mut u64,
    all_mids: &[(Mid, MediaKind)],
    own_audio_mid: Option<Mid>,
    own_video_mid: Option<Mid>,
    own_screen_mid: Option<Mid>,
    own_audio_pt: u8,
    own_video_pt: u8,
    mid_seq_watermark: &HashMap<Mid, u64>,
) -> Forwarded {
    let Some(slot) = get_or_create_slot(
        media.source_pid,
        source_slots,
        all_mids,
        own_audio_mid,
        own_video_mid,
        own_screen_mid,
        own_audio_pt,
        own_video_pt,
        mid_seq_watermark,
        media.is_screen,
    ) else {
        return Forwarded::NoSlot;
    };

    let (mid, next_seq, offset, pt) = if media.is_audio {
        (
            slot.audio_mid,
            &mut slot.audio_tx_seq,
            &mut slot.audio_seq_offset,
            slot.audio_pt,
        )
    } else if media.is_screen {
        let Some(screen_mid) = slot.screen_mid else {
            return Forwarded::NoScreenMid;
        };
        (
            screen_mid,
            &mut slot.screen_tx_seq,
            &mut slot.screen_seq_offset,
            slot.video_pt,
        )
    } else {
        (
            slot.video_mid,
            &mut slot.video_tx_seq,
            &mut slot.video_seq_offset,
            slot.video_pt,
        )
    };

    let current_seq = map_seq(media.seq_no, next_seq, offset);

    let mut api = rtc.direct_api();
    let Some(stream_tx) = api.stream_tx_by_mid(mid, None) else {
        return Forwarded::NoTxStream(mid);
    };

    *rtp_tx_count += 1;
    if *rtp_tx_count <= 20 || (*rtp_tx_count).is_multiple_of(500) {
        info!(
            source = %media.source_pid,
            ?mid, pt, seq = current_seq,
            total = *rtp_tx_count,
            is_audio = media.is_audio,
            is_screen = media.is_screen,
            "forwarding RTP"
        );
    }

    match stream_tx.write_rtp(
        pt.into(),
        current_seq.into(),
        media.time,
        media.wallclock,
        media.marker,
        (*media.ext_vals).clone(),
        !media.is_audio,
        media.payload.to_vec(),
    ) {
        Ok(()) => Forwarded::Written,
        Err(e) => Forwarded::WriteFailed(e),
    }
}

/// Parse (mid, MediaKind) pairs from the SDP answer.
/// This is more reliable than waiting for str0m's MediaAdded events,
/// which only fire after DTLS completes (Event::Connected).
pub fn parse_mids_from_sdp(sdp: &str) -> Vec<(Mid, MediaKind)> {
    let mut mids = Vec::new();
    let mut current_kind: Option<MediaKind> = None;
    for line in sdp.lines() {
        let line = line.trim();
        if line.starts_with("m=audio") {
            current_kind = Some(MediaKind::Audio);
        } else if line.starts_with("m=video") {
            current_kind = Some(MediaKind::Video);
        } else if let Some(kind) = current_kind {
            if let Some(mid_str) = line.strip_prefix("a=mid:") {
                let mid = Mid::from(mid_str.trim());
                mids.push((mid, kind));
                current_kind = None; // consumed
            }
        }
    }
    mids
}

pub fn parse_pts_from_sdp(sdp: &str) -> (Option<u8>, Option<u8>) {
    let mut audio_pt: Option<u8> = None;
    let mut video_pt: Option<u8> = None;
    for line in sdp.lines() {
        if line.starts_with("m=audio") && audio_pt.is_none() {
            audio_pt = line.split_whitespace().nth(3).and_then(|s| s.parse().ok());
        } else if line.starts_with("m=video") && video_pt.is_none() {
            video_pt = line.split_whitespace().nth(3).and_then(|s| s.parse().ok());
        }
    }
    (audio_pt, video_pt)
}

/// Replace `a=recvonly` with `a=sendrecv` only in active m-sections (port != 0).
/// Disabled m-sections (port=0, from stopped transceivers) are left untouched.
pub fn patch_sdp_directions(sdp: &str) -> String {
    let mut result = String::with_capacity(sdp.len());
    let mut m_section_active = true;
    for line in sdp.lines() {
        if line.starts_with("m=") {
            // m=audio 0 ... → disabled; m=audio 9 ... → active
            m_section_active = line
                .split_whitespace()
                .nth(1)
                .map(|port| port != "0")
                .unwrap_or(true);
        }
        if m_section_active && line == "a=recvonly" {
            result.push_str("a=sendrecv");
        } else {
            result.push_str(line);
        }
        result.push_str("\r\n");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ParticipantId;
    use str0m::media::{MediaKind, Mid};

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(n))
    }

    fn mid(s: &str) -> Mid {
        Mid::from(s)
    }

    fn no_watermarks() -> HashMap<Mid, u64> {
        HashMap::new()
    }

    fn stun_binding() -> Vec<u8> {
        let mut msg = vec![0x00, 0x01, 0x00, 0x00];
        msg.extend_from_slice(&STUN_MAGIC_COOKIE);
        msg.extend_from_slice(&[7u8; 12]);
        msg
    }

    #[test]
    fn announce_slots_sends_each_mapping_once() {
        let mut slots = HashMap::new();
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
        ];
        get_or_create_slot(
            pid(7),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        let (ws_tx, mut ws_rx) = WsSink::channel(8);
        let mut announced = HashMap::new();

        announce_slots(&slots, &mut announced, &ws_tx, "r");
        announce_slots(&slots, &mut announced, &ws_tx, "r");

        let sent: SdpMessage = serde_json::from_str(&ws_rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            sent,
            SdpMessage::SourceRouted {
                from: pid(7),
                room_id: "r".into(),
                audio_mid: "2".into(),
                video_mid: "3".into(),
            }
        );
        assert!(ws_rx.try_recv().is_err());

        slots.clear();
        announce_slots(&slots, &mut announced, &ws_tx, "r");
        assert!(announced.is_empty());
    }

    #[test]
    fn map_seq_keeps_source_gaps_and_order() {
        let mut next = 100;
        let mut offset = None;
        assert_eq!(map_seq(5000, &mut next, &mut offset), 100);
        assert_eq!(map_seq(5001, &mut next, &mut offset), 101);
        assert_eq!(
            map_seq(5004, &mut next, &mut offset),
            104,
            "a gap stays a gap"
        );
        assert_eq!(
            map_seq(5002, &mut next, &mut offset),
            102,
            "a late packet keeps its place"
        );
        assert_eq!(next, 105);
    }

    #[test]
    fn map_seq_rebases_after_a_large_jump() {
        let mut next = 0;
        let mut offset = None;
        map_seq(10, &mut next, &mut offset);
        assert_eq!(map_seq(60_000, &mut next, &mut offset), 1);
        assert_eq!(map_seq(60_001, &mut next, &mut offset), 2);
    }

    #[test]
    fn is_stun_matches_header_only() {
        assert!(is_stun(&stun_binding()));
        let mut rtp = stun_binding();
        rtp[0] = 0x80;
        assert!(!is_stun(&rtp));
        assert!(!is_stun(&[0u8; 19]));
        let mut big = stun_binding();
        big.resize(STUN_MAX_LEN + 1, 0);
        assert!(!is_stun(&big));
    }

    fn test_peer() -> (SfuPeer, mpsc::UnboundedReceiver<PeerCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ws_tx, _ws_rx) = WsSink::channel(8);
        let peer = SfuPeer {
            cmd_tx,
            ws_tx,
            gen: 0,
            audio_inflight: Arc::new(AtomicUsize::new(0)),
            video_inflight: Arc::new(AtomicUsize::new(0)),
            udp_inflight: Arc::new(AtomicUsize::new(0)),
        };
        (peer, cmd_rx)
    }

    #[test]
    fn path_watch_ends_only_after_the_limit_without_connectivity() {
        let t0 = Instant::now();
        let limit = Duration::from_secs(15);
        let mut path = PathWatch::new(t0, limit);
        assert!(!path.is_dead(t0 + Duration::from_secs(14)));
        assert!(path.is_dead(t0 + limit));

        path.observe(IceConnectionState::Connected, t0 + Duration::from_secs(1));
        assert!(!path.is_dead(t0 + Duration::from_secs(60)));

        path.observe(
            IceConnectionState::Disconnected,
            t0 + Duration::from_secs(60),
        );
        path.observe(IceConnectionState::Checking, t0 + Duration::from_secs(61));
        path.observe(
            IceConnectionState::Disconnected,
            t0 + Duration::from_secs(70),
        );
        assert!(!path.is_dead(t0 + Duration::from_secs(74)));
        assert!(path.is_dead(t0 + Duration::from_secs(75)));

        path.observe(IceConnectionState::Completed, t0 + Duration::from_secs(76));
        assert!(!path.is_dead(t0 + Duration::from_secs(200)));
    }

    #[test]
    fn keyframe_request_reaches_only_the_mapped_source() {
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
            (mid("4"), MediaKind::Audio),
            (mid("5"), MediaKind::Video),
        ];
        let mut slots = HashMap::new();
        for source in [pid(2), pid(3)] {
            get_or_create_slot(
                source,
                &mut slots,
                &all_mids,
                Some(mid("0")),
                Some(mid("1")),
                None,
                111,
                96,
                &no_watermarks(),
                false,
            );
        }
        let (own, mut own_rx) = test_peer();
        let (a, mut a_rx) = test_peer();
        let (b, mut b_rx) = test_peer();
        let peers = HashMap::from([(pid(1), own), (pid(2), a), (pid(3), b)]);

        request_source_keyframe(pid(1), &peers, &slots, slots[&pid(3)].video_mid);
        request_source_keyframe(pid(1), &peers, &slots, slots[&pid(3)].audio_mid);
        request_source_keyframe(pid(1), &peers, &slots, mid("9"));

        assert_eq!(keyframe_requests(&mut own_rx), 0);
        assert_eq!(keyframe_requests(&mut a_rx), 0);
        assert_eq!(keyframe_requests(&mut b_rx), 1);
    }

    #[test]
    fn keyframe_is_due_at_most_once_per_interval() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(keyframe_due(&mut last, t0));
        assert!(!keyframe_due(&mut last, t0 + Duration::from_millis(100)));
        assert!(!keyframe_due(
            &mut last,
            t0 + KEYFRAME_MIN_INTERVAL - Duration::from_millis(1)
        ));
        assert!(keyframe_due(&mut last, t0 + KEYFRAME_MIN_INTERVAL));
    }

    #[tokio::test]
    async fn failed_send_is_counted() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let counters = Counters::default();
        socket.writable().await.unwrap();

        send_datagram(&socket, &counters, &[0; 8], peer.local_addr().unwrap());
        assert_eq!(counters.snapshot(0, 0).send_errors, 0);

        send_datagram(&socket, &counters, &[0; 8], "[::1]:9".parse().unwrap());
        assert_eq!(counters.snapshot(0, 0).send_errors, 1);
    }

    #[tokio::test]
    async fn run_media_ends_when_the_path_never_connects() {
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(1, 1);
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let local_addr = socket.local_addr().unwrap();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ws_tx, _ws_rx) = WsSink::channel(8);
        let peers: Peers = Arc::new(RwLock::new(HashMap::new()));
        let routes: RouteTable = Arc::default();
        let ice_ufrag = UfragRegistration::new(&routes, &mut server, pid(1), 0);
        let tap = crate::sfu::tap::room_tap(&Default::default(), "r");

        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            run_media(
                server,
                socket,
                local_addr,
                pid(1),
                cmd_rx,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                ice_ufrag,
                peers,
                routes,
                audio_pt,
                video_pt,
                mids,
                ws_tx,
                "r".into(),
                0,
                tap,
                Duration::from_millis(50),
                Arc::new(RoomSpeakers::default()),
                Arc::new(Counters::default()),
            ),
        )
        .await
        .expect("media task still running");
        assert!(matches!(exit, MediaExit::PathLost(_)));
    }

    async fn run_media_to_exit(
        mut server: str0m::Rtc,
        mids: Vec<(Mid, MediaKind)>,
        cmd_rx: mpsc::UnboundedReceiver<PeerCmd>,
    ) -> MediaExit {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let local_addr = socket.local_addr().unwrap();
        let (ws_tx, _ws_rx) = WsSink::channel(8);
        let routes: RouteTable = Arc::default();
        let ice_ufrag = UfragRegistration::new(&routes, &mut server, pid(1), 0);
        tokio::time::timeout(
            Duration::from_secs(2),
            run_media(
                server,
                socket,
                local_addr,
                pid(1),
                cmd_rx,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                ice_ufrag,
                Arc::new(RwLock::new(HashMap::new())),
                routes,
                111,
                96,
                mids,
                ws_tx,
                "r".into(),
                0,
                crate::sfu::tap::room_tap(&Default::default(), "r"),
                Duration::from_secs(60),
                Arc::new(RoomSpeakers::default()),
                Arc::new(Counters::default()),
            ),
        )
        .await
        .expect("media task still running")
    }

    #[tokio::test]
    async fn run_media_reports_a_session_ended_by_str0m() {
        let (mut server, mids, _, _) = setup_server_rtc(1, 1);
        server.disconnect();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let exit = run_media_to_exit(server, mids, cmd_rx).await;
        assert!(matches!(exit, MediaExit::Closed(_)));
    }

    #[tokio::test]
    async fn run_media_reports_a_released_peer_when_its_queue_closes() {
        let (server, mids, _, _) = setup_server_rtc(1, 1);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_tx);

        let exit = run_media_to_exit(server, mids, cmd_rx).await;
        assert!(matches!(exit, MediaExit::Released));
    }

    fn stun_binding_for(username: &[u8]) -> Vec<u8> {
        let mut msg = stun_binding();
        let size = u16::try_from(username.len()).unwrap();
        msg.extend_from_slice(&[0x80, 0x29, 0x00, 0x08]);
        msg.extend_from_slice(&[1u8; 8]);
        msg.extend_from_slice(&STUN_ATTR_USERNAME.to_be_bytes());
        msg.extend_from_slice(&size.to_be_bytes());
        msg.extend_from_slice(username);
        msg.resize(msg.len().next_multiple_of(4), 0);
        let body = u16::try_from(msg.len() - STUN_HEADER_LEN).unwrap();
        msg[2..4].copy_from_slice(&body.to_be_bytes());
        msg
    }

    #[test]
    fn stun_local_ufrag_reads_the_username_prefix() {
        assert_eq!(
            stun_local_ufrag(&stun_binding_for(b"srv1:cli9")),
            Some(&b"srv1"[..])
        );
        assert_eq!(stun_local_ufrag(&stun_binding()), None);
        assert_eq!(stun_local_ufrag(&stun_binding_for(b"nocolon")), None);
        let mut cut = stun_binding_for(b"srv1:cli9");
        cut.truncate(cut.len() - 8);
        assert_eq!(stun_local_ufrag(&cut), None);
    }

    #[test]
    fn stun_limiter_caps_each_source_per_window() {
        let t0 = Instant::now();
        let a: SocketAddr = "10.0.0.1:1000".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:1000".parse().unwrap();
        let mut limiter = StunLimiter::default();
        let allowed = (0..STUN_PER_SOURCE * 3)
            .filter(|_| limiter.allow(a, t0))
            .count();
        assert_eq!(allowed, STUN_PER_SOURCE as usize);
        assert!(limiter.allow(b, t0));
        assert!(limiter.allow(a, t0 + STUN_WINDOW));
    }

    #[test]
    fn stun_limiter_bounds_the_source_table() {
        let t0 = Instant::now();
        let mut limiter = StunLimiter::default();
        let source = |i: usize| SocketAddr::from(([10, 0, (i >> 8) as u8, i as u8], 1));
        for i in 0..STUN_SOURCES_CAP {
            assert!(limiter.allow(source(i), t0));
        }
        assert!(limiter.allow(source(STUN_SOURCES_CAP), t0));
        assert!(limiter.sources.len() <= STUN_SOURCES_CAP);
        assert!(limiter.allow(source(STUN_SOURCES_CAP + 1), t0 + STUN_WINDOW));
        assert!(limiter.sources.len() <= STUN_SOURCES_CAP);
    }

    #[test]
    fn stun_limiter_admits_new_sources_while_old_ones_stay_busy() {
        let t0 = Instant::now();
        let mut limiter = StunLimiter::default();
        let source = |i: usize| SocketAddr::from(([10, 0, (i >> 8) as u8, i as u8], 1));
        for step in 0..3u32 {
            let now = t0 + STUN_WINDOW * step;
            for i in 0..STUN_SOURCES_CAP {
                limiter.allow(source(i), now);
            }
            let fresh = SocketAddr::from(([192, 168, 0, 1], 5000 + step as u16));
            assert!(limiter.allow(fresh, now));
            assert!(limiter.sources.len() <= STUN_SOURCES_CAP);
        }
    }

    #[tokio::test]
    async fn remote_ice_restart_updates_the_routed_ufrag() {
        use str0m::media::Direction;
        let mut browser = str0m::Rtc::builder().build();
        let mut changes = browser.sdp_api();
        changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        let (offer, pending) = changes.apply().unwrap();
        let mut server = str0m::RtcConfig::new().build();
        let answer = server.sdp_api().accept_offer(offer).unwrap();
        browser.sdp_api().accept_answer(pending, answer).unwrap();
        let routes: RouteTable = Arc::default();
        let mut registration = UfragRegistration::new(&routes, &mut server, pid(1), 0);
        let before = Arc::clone(&registration.current);

        let mut changes = browser.sdp_api();
        changes.ice_restart(false);
        let (offer, _) = changes.apply().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut all_mids = Vec::new();
        handle_renegotiation(
            &mut server,
            &socket,
            &pid(1),
            offer.to_sdp_string(),
            reply_tx,
            &mut all_mids,
            &Counters::default(),
        );
        assert!(registration.sync(&mut server));
        assert!(!registration.sync(&mut server));
        let after = Arc::clone(&registration.current);
        assert_ne!(before, after);
        assert_eq!(routes.ufrag_owner(before.as_bytes()), None);
        assert_eq!(routes.ufrag_count(), 1);
        assert!(reply_rx
            .await
            .unwrap()
            .contains(&format!("a=ice-ufrag:{after}\r\n")));

        let reader_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = reader_socket.local_addr().unwrap();
        let (peer, mut rx) = test_peer();
        let peers: Peers = Arc::new(RwLock::new(HashMap::from([(pid(1), peer)])));
        tokio::spawn(udp_reader(
            reader_socket,
            peers,
            Arc::clone(&routes),
            Arc::default(),
        ));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stale = stun_binding_for(format!("{before}:cli").as_bytes());
        client.send_to(&stale, server_addr).await.unwrap();
        let check = stun_binding_for(format!("{after}:cli").as_bytes());
        client.send_to(&check, server_addr).await.unwrap();
        assert_eq!(recv_udp(&mut rx).await, check);

        drop(registration);
        assert_eq!(routes.ufrag_count(), 0);
    }

    fn register_ufrag(routes: &Routes, ufrag: &str, pid: ParticipantId, gen: u64) {
        routes
            .by_ufrag
            .insert(ufrag.into(), RouteOwner { pid, gen });
    }

    fn rtc_with_ufrag(ufrag: &str) -> str0m::Rtc {
        let mut rtc = str0m::Rtc::new();
        rtc.direct_api().set_local_ice_credentials(str0m::IceCreds {
            ufrag: ufrag.into(),
            pass: "p".repeat(22),
        });
        rtc
    }

    #[test]
    fn unknown_stun_is_rate_limited_before_its_ufrag_is_looked_up() {
        let routes = Routes::default();
        register_ufrag(&routes, "srv1", pid(1), 7);
        let mut limiter = StunLimiter::default();
        let flooder: SocketAddr = "10.0.0.1:1000".parse().unwrap();
        let other: SocketAddr = "10.0.0.2:1000".parse().unwrap();
        let wrong = stun_binding_for(b"nope:cli");
        let valid = stun_binding_for(b"srv1:cli");

        for _ in 0..STUN_PER_SOURCE {
            assert_eq!(route_datagram(&routes, &mut limiter, &wrong, flooder), None);
        }
        // The wrong ufrags used up the source's allowance.
        assert_eq!(route_datagram(&routes, &mut limiter, &valid, flooder), None);
        assert_eq!(
            route_datagram(&routes, &mut limiter, &valid, other),
            Some((pid(1), Some(7)))
        );
    }

    #[test]
    fn only_stun_from_an_unknown_source_reaches_the_limiter() {
        let routes = Routes::default();
        let mut limiter = StunLimiter::default();
        let known: SocketAddr = "10.0.0.1:1000".parse().unwrap();
        let unknown: SocketAddr = "10.0.0.2:1000".parse().unwrap();
        routes.insert(known, pid(1));

        let rtp = [0x80u8; 64];
        assert_eq!(route_datagram(&routes, &mut limiter, &rtp, unknown), None);
        assert_eq!(
            route_datagram(&routes, &mut limiter, &rtp, known),
            Some((pid(1), None))
        );
        assert_eq!(
            route_datagram(&routes, &mut limiter, &stun_binding(), known),
            Some((pid(1), None))
        );
        assert!(limiter.sources.is_empty());

        assert_eq!(
            route_datagram(&routes, &mut limiter, &stun_binding(), unknown),
            None
        );
        assert_eq!(limiter.sources.len(), 1);
    }

    #[test]
    fn ufrag_index_holds_one_entry_per_live_media_task() {
        let routes: RouteTable = Arc::default();
        let owner = |pid, gen| Some(RouteOwner { pid, gen });

        let old = UfragRegistration::new(&routes, &mut rtc_with_ufrag("aaaa"), pid(1), 1);
        let other = UfragRegistration::new(&routes, &mut rtc_with_ufrag("bbbb"), pid(2), 2);
        // The same participant offers again: both tasks are indexed until
        // the replaced one ends.
        let new = UfragRegistration::new(&routes, &mut rtc_with_ufrag("cccc"), pid(1), 3);
        assert_eq!(routes.ufrag_owner(b"aaaa"), owner(pid(1), 1));
        assert_eq!(routes.ufrag_owner(b"cccc"), owner(pid(1), 3));
        assert_eq!(routes.ufrag_count(), 3);

        drop(old);
        assert_eq!(routes.ufrag_owner(b"aaaa"), None);
        assert_eq!(routes.ufrag_owner(b"cccc"), owner(pid(1), 3));
        drop(new);
        drop(other);
        assert_eq!(routes.ufrag_count(), 0);
    }

    #[test]
    fn colliding_ufrag_stays_with_its_first_owner() {
        let routes: RouteTable = Arc::default();
        let first = UfragRegistration::new(&routes, &mut rtc_with_ufrag("same"), pid(1), 1);
        let second = UfragRegistration::new(&routes, &mut rtc_with_ufrag("same"), pid(2), 2);
        let first_owner = Some(RouteOwner {
            pid: pid(1),
            gen: 1,
        });
        assert_eq!(routes.ufrag_owner(b"same"), first_owner);

        drop(second);
        assert_eq!(routes.ufrag_owner(b"same"), first_owner);
        drop(first);
        assert_eq!(routes.ufrag_count(), 0);
    }

    #[tokio::test]
    async fn udp_reader_drops_stun_for_a_replaced_media_task() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = socket.local_addr().unwrap();
        let (mut current, mut rx) = test_peer();
        current.gen = 2;
        let peers: Peers = Arc::new(RwLock::new(HashMap::from([(pid(1), current)])));
        let routes: RouteTable = Arc::default();
        register_ufrag(&routes, "old1", pid(1), 1);
        register_ufrag(&routes, "new2", pid(1), 2);
        tokio::spawn(udp_reader(
            socket,
            peers,
            Arc::clone(&routes),
            Arc::default(),
        ));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let to_old = stun_binding_for(b"old1:cli");
        client.send_to(&to_old, server_addr).await.unwrap();
        let to_new = stun_binding_for(b"new2:cli");
        client.send_to(&to_new, server_addr).await.unwrap();

        assert_eq!(recv_udp(&mut rx).await, to_new);
        assert!(rx.try_recv().is_err());
    }

    async fn recv_udp(rx: &mut mpsc::UnboundedReceiver<PeerCmd>) -> Vec<u8> {
        match tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
            Ok(Some(PeerCmd::UdpPacket { data, .. })) => data,
            _ => panic!("no UDP packet"),
        }
    }

    #[tokio::test]
    async fn udp_reader_routes_unknown_stun_by_ufrag_only() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = socket.local_addr().unwrap();
        let (a, mut a_rx) = test_peer();
        let (b, mut b_rx) = test_peer();
        let peers: Peers = Arc::new(RwLock::new(HashMap::from([(pid(1), a), (pid(2), b)])));
        let routes: RouteTable = Arc::default();
        register_ufrag(&routes, "ufraga", pid(1), 0);
        register_ufrag(&routes, "ufragb", pid(2), 0);
        tokio::spawn(udp_reader(
            socket,
            Arc::clone(&peers),
            Arc::clone(&routes),
            Arc::default(),
        ));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&[0x80; 64], server_addr).await.unwrap();
        client.send_to(&stun_binding(), server_addr).await.unwrap();
        let unknown = stun_binding_for(b"other:cli");
        client.send_to(&unknown, server_addr).await.unwrap();
        let to_b = stun_binding_for(b"ufragb:cli");
        client.send_to(&to_b, server_addr).await.unwrap();

        assert_eq!(recv_udp(&mut b_rx).await, to_b);
        assert!(b_rx.try_recv().is_err());
        assert!(a_rx.try_recv().is_err());

        routes.insert(client.local_addr().unwrap(), pid(2));
        client.send_to(&[0x80; 64], server_addr).await.unwrap();
        assert_eq!(recv_udp(&mut b_rx).await, vec![0x80; 64]);
        assert!(a_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn udp_reader_bounds_queued_packets_per_peer() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = socket.local_addr().unwrap();
        let (a, mut a_rx) = test_peer();
        let inflight = Arc::clone(&a.udp_inflight);
        inflight.store(UDP_INFLIGHT_CAP - 1, Ordering::Relaxed);
        let peers: Peers = Arc::new(RwLock::new(HashMap::from([(pid(1), a)])));
        let routes: RouteTable = Arc::default();
        let counters = Arc::new(Counters::default());
        tokio::spawn(udp_reader(
            socket,
            Arc::clone(&peers),
            Arc::clone(&routes),
            Arc::clone(&counters),
        ));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        routes.insert(client.local_addr().unwrap(), pid(1));
        client.send_to(&[0x80; 64], server_addr).await.unwrap();
        client.send_to(&[0x81; 64], server_addr).await.unwrap();
        client
            .send_to(&stun_binding_for(b"ufraga:x"), server_addr)
            .await
            .unwrap();

        assert_eq!(recv_udp(&mut a_rx).await, vec![0x80; 64]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(a_rx.try_recv().is_err());
        assert_eq!(inflight.load(Ordering::Relaxed), UDP_INFLIGHT_CAP);
        assert_eq!(counters.snapshot(0, 0).datagrams_dropped, 2);
    }

    // ── parse_mids_from_sdp ─────────────────────────────────────────

    #[test]
    fn test_parse_mids_from_sdp_basic() {
        let sdp = "\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:2\r\n";
        let mids = parse_mids_from_sdp(sdp);
        assert_eq!(mids.len(), 3);
        assert_eq!(mids[0], (mid("0"), MediaKind::Audio));
        assert_eq!(mids[1], (mid("1"), MediaKind::Video));
        assert_eq!(mids[2], (mid("2"), MediaKind::Video));
    }

    #[test]
    fn test_parse_mids_from_sdp_empty() {
        assert!(parse_mids_from_sdp("").is_empty());
    }

    #[test]
    fn test_parse_mids_from_sdp_no_mid_line() {
        let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";
        assert!(parse_mids_from_sdp(sdp).is_empty());
    }

    // ── parse_pts_from_sdp ──────────────────────────────────────────

    #[test]
    fn test_parse_pts_from_sdp() {
        let sdp = "\
m=audio 9 UDP/TLS/RTP/SAVPF 111 112\r\n\
a=mid:0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
a=mid:1\r\n";
        let (audio, video) = parse_pts_from_sdp(sdp);
        assert_eq!(audio, Some(111));
        assert_eq!(video, Some(96));
    }

    #[test]
    fn test_parse_pts_from_sdp_empty() {
        let (audio, video) = parse_pts_from_sdp("");
        assert_eq!(audio, None);
        assert_eq!(video, None);
    }

    // ── patch_sdp_directions ────────────────────────────────────────

    #[test]
    fn test_patch_sdp_directions_active() {
        let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\n";
        let patched = patch_sdp_directions(sdp);
        assert!(patched.contains("a=sendrecv"));
        assert!(!patched.contains("a=recvonly"));
    }

    #[test]
    fn test_patch_sdp_directions_disabled_section() {
        let sdp = "m=audio 0 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\n";
        let patched = patch_sdp_directions(sdp);
        assert!(patched.contains("a=recvonly"));
        assert!(!patched.contains("a=sendrecv"));
    }

    #[test]
    fn test_patch_sdp_directions_mixed() {
        let sdp = "\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=recvonly\r\n\
m=video 0 UDP/TLS/RTP/SAVPF 96\r\n\
a=recvonly\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=recvonly\r\n";
        let patched = patch_sdp_directions(sdp);
        let lines: Vec<&str> = patched.lines().collect();
        // First audio section (port=9) → sendrecv
        assert_eq!(lines[1], "a=sendrecv");
        // Second video section (port=0) → stays recvonly
        assert_eq!(lines[3], "a=recvonly");
        // Third video section (port=9) → sendrecv
        assert_eq!(lines[5], "a=sendrecv");
    }

    // ── get_or_create_slot ──────────────────────────────────────────

    fn make_mids() -> Vec<(Mid, MediaKind)> {
        vec![
            (mid("0"), MediaKind::Audio), // own audio
            (mid("1"), MediaKind::Video), // own video
            (mid("2"), MediaKind::Audio), // slot for peer 1
            (mid("3"), MediaKind::Video), // slot for peer 1
            (mid("4"), MediaKind::Audio), // slot for peer 2
            (mid("5"), MediaKind::Video), // slot for peer 2
            (mid("6"), MediaKind::Video), // screen for peer 1
            (mid("7"), MediaKind::Video), // screen for peer 2
        ]
    }

    #[test]
    fn test_slot_creation() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_audio = Some(mid("0"));
        let own_video = Some(mid("1"));

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_some());
        let slot = slot.unwrap();
        assert_eq!(slot.audio_mid, mid("2"));
        assert_eq!(slot.video_mid, mid("3"));
        assert_eq!(slot.audio_pt, 111);
        assert_eq!(slot.video_pt, 96);
    }

    #[test]
    fn test_slot_reuse() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_audio = Some(mid("0"));
        let own_video = Some(mid("1"));

        // Create slot
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        // Get same slot again
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_some());
        assert_eq!(slot.unwrap().audio_mid, mid("2")); // same mid
        assert_eq!(slots.len(), 1); // still just one slot
    }

    #[test]
    fn test_slot_different_peers_get_different_mids() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_audio = Some(mid("0"));
        let own_video = Some(mid("1"));

        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );

        assert_eq!(slots.len(), 2);
        let s1 = slots.get(&pid(1)).unwrap();
        let s2 = slots.get(&pid(2)).unwrap();
        assert_ne!(s1.audio_mid, s2.audio_mid);
        assert_ne!(s1.video_mid, s2.video_mid);
    }

    #[test]
    fn test_slot_screen_mid_not_preassigned() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_audio = Some(mid("0"));
        let own_video = Some(mid("1"));

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        // Screen mid is NOT pre-assigned — it's assigned lazily when screen
        // share media actually arrives.
        assert!(slot.screen_mid.is_none());

        // A non-screen call must NOT assign a screen_mid even when a free video mid exists.
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        assert!(slot.screen_mid.is_none());

        // Only when actual screen media is forwarded does the lazy upgrade fire.
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        )
        .unwrap();
        assert!(slot.screen_mid.is_some());
    }

    /// Regression test for R1: screen-share restart produces a black tile.
    ///
    /// Sequence under test:
    ///   1. slot created, screen_mid lazily assigned via second get_or_create_slot call.
    ///   2. sharer stops → SourceScreenStopped handler resets screen_mid to None.
    ///   3. sharer restarts → get_or_create_slot finds screen_mid is None again,
    ///      re-assigns a free video mid, gained_screen_mid fires, screen_share_routed
    ///      is emitted to the receiver.
    #[test]
    fn test_source_screen_stopped_resets_mid_enabling_restart() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_audio = Some(mid("0"));
        let own_video = Some(mid("1"));

        // 1. Create slot, then simulate a screen packet arriving (media_is_screen = true).
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        )
        .unwrap();
        let assigned_mid = slot.screen_mid;
        assert!(
            assigned_mid.is_some(),
            "screen_mid should be Some after lazy upgrade"
        );

        // 2. SourceScreenStopped handler: reset screen_mid to None.
        if let Some(slot) = slots.get_mut(&pid(1)) {
            if slot.screen_mid.is_some() {
                slot.screen_mid = None;
            }
        }
        assert!(
            slots.get(&pid(1)).unwrap().screen_mid.is_none(),
            "screen_mid should be None after stop"
        );

        // 3. Sharer restarts: get_or_create_slot re-assigns a free video mid.
        //    Before the call: had_screen_mid = false (None).
        let had_screen_mid_before = slots.get(&pid(1)).and_then(|s| s.screen_mid).is_some();
        assert!(!had_screen_mid_before);

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_audio,
            own_video,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        )
        .unwrap();
        let gained_screen_mid = !had_screen_mid_before && slot.screen_mid.is_some();

        assert!(
            slot.screen_mid.is_some(),
            "screen_mid should be re-assigned after restart"
        );
        assert!(
            gained_screen_mid,
            "gained_screen_mid must be true → screen_share_routed will fire"
        );
    }

    #[test]
    fn test_slot_no_free_mids() {
        // Only own mids, no slots available
        let all_mids = vec![(mid("0"), MediaKind::Audio), (mid("1"), MediaKind::Video)];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_none());
    }

    // ── Slot exhaustion & 3rd peer overflow ─────────────────────────

    #[test]
    fn test_slot_exhaustion_third_peer() {
        // Without screen_mid pre-allocation, peer 1 takes audio+video only.
        // own(a,v) + peer1(a,v) + peer2(a,v) = 6 mids.
        // With only 6 mids, peer 3 has no free audio/video.
        let all_mids = vec![
            (mid("0"), MediaKind::Audio), // own audio
            (mid("1"), MediaKind::Video), // own video
            (mid("2"), MediaKind::Audio), // peer 1 audio
            (mid("3"), MediaKind::Video), // peer 1 video
            (mid("4"), MediaKind::Audio), // peer 2 audio
            (mid("5"), MediaKind::Video), // peer 2 video
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        assert!(get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false
        )
        .is_some());
        assert!(get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false
        )
        .is_some());
        // Peer 3 — no free audio/video mid
        assert!(get_or_create_slot(
            pid(3),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false
        )
        .is_none());
    }

    // ── Slot reuse after peer removal ───────────────────────────────

    #[test]
    fn test_slot_freed_after_peer_removal() {
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        // Peer 1 takes the only available slot
        assert!(get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false
        )
        .is_some());
        // No room for peer 2
        assert!(get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false
        )
        .is_none());

        // Remove peer 1 → frees mid("2") and mid("3")
        slots.remove(&pid(1));

        // Now peer 2 can get a slot
        let slot = get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_some());
        let slot = slot.unwrap();
        assert_eq!(slot.audio_mid, mid("2"));
        assert_eq!(slot.video_mid, mid("3"));
    }

    // ── Screen mid upgrade ──────────────────────────────────────────

    #[test]
    fn test_slot_screen_mid_upgrade_on_new_mid() {
        // Initially no screen mid available
        let mut all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        assert!(slot.screen_mid.is_none()); // no free video mid for screen

        // A new video mid becomes available (renegotiation added it)
        all_mids.push((mid("4"), MediaKind::Video));

        // Re-access the slot with actual screen media — should pick up screen mid
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        )
        .unwrap();
        assert_eq!(slot.screen_mid, Some(mid("4")));
    }

    // ── own_screen_mid exclusion ────────────────────────────────────

    #[test]
    fn test_slot_excludes_own_screen_mid() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));
        let own_s = Some(mid("6")); // reserve mid("6") as own screen

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            own_s,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        // Slot should NOT use mid("6") for its video or screen
        assert_ne!(slot.video_mid, mid("6"));
        assert_ne!(slot.screen_mid, Some(mid("6")));
    }

    // ── Multiple peers with screen mids ─────────────────────────────

    #[test]
    fn test_two_peers_get_screen_mids_lazily() {
        let all_mids = make_mids(); // 8 mids: own(a,v) + 3 peer pairs
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        // Initial creation — screen_mid is None (lazy).
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );

        assert!(slots.get(&pid(1)).unwrap().screen_mid.is_none());
        assert!(slots.get(&pid(2)).unwrap().screen_mid.is_none());

        // Actual screen packets trigger lazy screen_mid assignment.
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );
        get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );

        let s1 = slots.get(&pid(1)).unwrap();
        let s2 = slots.get(&pid(2)).unwrap();

        // Both should now have screen mids
        assert!(s1.screen_mid.is_some());
        assert!(s2.screen_mid.is_some());
        // Screen mids should be different
        assert_ne!(s1.screen_mid, s2.screen_mid);
        // No mid should be shared across slots
        let all_used: Vec<Mid> = vec![
            s1.audio_mid,
            s1.video_mid,
            s1.screen_mid.unwrap(),
            s2.audio_mid,
            s2.video_mid,
            s2.screen_mid.unwrap(),
        ];
        let unique: std::collections::HashSet<Mid> = all_used.iter().copied().collect();
        assert_eq!(
            unique.len(),
            all_used.len(),
            "all mids should be unique across slots"
        );
    }

    // ── Regression: screen_mid must only be assigned for real screen media ──

    /// Regression test: a camera-only source must never have a screen_mid
    /// assigned just because a free video mid exists. Previously, the
    /// existing-source branch would opportunistically assign a screen_mid on
    /// every get_or_create_slot call, stealing a video mid from the pool and
    /// diverging mid ordering from the frontend's pre-allocated transceiver pool.
    #[test]
    fn screen_mid_assigned_only_for_screen_media() {
        let all_mids = make_mids();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        // Create a slot for a camera-only source (media_is_screen = false).
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        // A second non-screen call must NOT assign a screen_mid, even though a free video mid exists.
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(
            slots.get(&pid(1)).unwrap().screen_mid.is_none(),
            "non-screen media must not assign a screen_mid"
        );

        // Once actual screen media is forwarded, the screen_mid IS assigned.
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );
        assert!(
            slots.get(&pid(1)).unwrap().screen_mid.is_some(),
            "screen media must assign a screen_mid"
        );
    }

    // ── Seq number tracking ─────────────────────────────────────────

    #[test]
    fn test_slot_seq_numbers_start_at_zero() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        assert_eq!(slot.audio_tx_seq, 0);
        assert_eq!(slot.video_tx_seq, 0);
        assert_eq!(slot.screen_tx_seq, 0);
    }

    // ── PT values ───────────────────────────────────────────────────

    #[test]
    fn test_slot_inherits_correct_pts() {
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        )
        .unwrap();
        assert_eq!(slot.audio_pt, 111);
        assert_eq!(slot.video_pt, 96);

        // Different PTs
        slots.clear();
        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            109,
            100,
            &no_watermarks(),
            false,
        )
        .unwrap();
        assert_eq!(slot.audio_pt, 109);
        assert_eq!(slot.video_pt, 100);
    }

    // ── parse_mids_from_sdp edge cases ──────────────────────────────

    #[test]
    fn test_parse_mids_from_sdp_many_sections() {
        // Simulate a large SDP with 7 peer slots (1 audio + 1 video each) + own
        let mut sdp = String::new();
        for i in 0..15 {
            let kind = if i % 2 == 0 { "audio" } else { "video" };
            sdp.push_str(&format!(
                "m={kind} 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:{i}\r\n"
            ));
        }
        let mids = parse_mids_from_sdp(&sdp);
        assert_eq!(mids.len(), 15);
    }

    #[test]
    fn test_parse_mids_from_sdp_disabled_sections() {
        let sdp = "\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
m=video 0 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:2\r\n";
        let mids = parse_mids_from_sdp(sdp);
        // parse_mids_from_sdp doesn't filter disabled sections — it parses all
        assert_eq!(mids.len(), 3);
    }

    #[test]
    fn test_parse_pts_from_sdp_multiple_audio_video() {
        // Only first audio and first video PT should be returned
        let sdp = "\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 109\r\n\
a=mid:2\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 100\r\n\
a=mid:3\r\n";
        let (audio, video) = parse_pts_from_sdp(sdp);
        assert_eq!(audio, Some(111)); // first audio
        assert_eq!(video, Some(96)); // first video
    }

    // ── patch_sdp_directions edge cases ─────────────────────────────

    #[test]
    fn test_patch_sdp_directions_sendrecv_untouched() {
        let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\n";
        let patched = patch_sdp_directions(sdp);
        assert!(patched.contains("a=sendrecv"));
    }

    #[test]
    fn test_patch_sdp_directions_sendonly_untouched() {
        let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendonly\r\n";
        let patched = patch_sdp_directions(sdp);
        assert!(patched.contains("a=sendonly"));
        assert!(!patched.contains("a=sendrecv"));
    }

    #[test]
    fn test_patch_sdp_directions_no_m_section() {
        let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\n";
        let patched = patch_sdp_directions(sdp);
        assert_eq!(patched, "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\n");
    }

    // ── Slot with only audio free (no video) ────────────────────────

    #[test]
    fn test_slot_fails_when_only_audio_free() {
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio), // free audio, but no free video
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_none(), "should fail: free audio but no free video");
    }

    #[test]
    fn test_slot_fails_when_only_video_free() {
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Video), // free video, but no free audio
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        let slot = get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            Some(mid("0")),
            Some(mid("1")),
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert!(slot.is_none(), "should fail: free video but no free audio");
    }

    // ── Slot churn: create, remove, create different peer ───────────

    #[test]
    fn test_slot_churn_cycle() {
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        // Cycle: create → remove → create different peer → remove → create first again
        for round in 0..3 {
            let peer = pid(round as u128 + 1);
            let slot = get_or_create_slot(
                peer,
                &mut slots,
                &all_mids,
                own_a,
                own_v,
                None,
                111,
                96,
                &no_watermarks(),
                false,
            );
            assert!(slot.is_some(), "round {round}: should get slot");
            assert_eq!(slots.len(), 1);
            slots.remove(&peer);
            assert_eq!(slots.len(), 0);
        }
    }

    // ── Concurrent slots with screen mid contention ─────────────────

    #[test]
    fn test_three_peers_get_screen_mids_lazily() {
        // 3 peer slots: each needs audio+video. Extra video mids are available
        // for screen but are NOT pre-assigned — only assigned on second access.
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),  // own audio
            (mid("1"), MediaKind::Video),  // own video
            (mid("2"), MediaKind::Audio),  // peer 1 audio
            (mid("3"), MediaKind::Video),  // peer 1 video
            (mid("4"), MediaKind::Audio),  // peer 2 audio
            (mid("5"), MediaKind::Video),  // peer 2 video
            (mid("6"), MediaKind::Audio),  // peer 3 audio
            (mid("7"), MediaKind::Video),  // peer 3 video
            (mid("8"), MediaKind::Video),  // extra screen video 1
            (mid("9"), MediaKind::Video),  // extra screen video 2
            (mid("10"), MediaKind::Video), // extra screen video 3
        ];
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));

        // First creation — no screen_mid.
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        get_or_create_slot(
            pid(3),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );
        assert_eq!(slots.len(), 3, "all 3 peers should get slots");
        assert!(
            slots.values().all(|s| s.screen_mid.is_none()),
            "no screen mids pre-assigned"
        );

        // Actual screen packets trigger lazy screen_mid assignment.
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );
        get_or_create_slot(
            pid(2),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );
        get_or_create_slot(
            pid(3),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            true,
        );

        let screens: Vec<_> = slots.values().filter(|s| s.screen_mid.is_some()).collect();
        assert_eq!(
            screens.len(),
            3,
            "each peer should get a screen mid after lazy upgrade"
        );
    }

    // ── needs_renegotiation ───────────────────────────────────────────

    #[test]
    fn test_needs_renegotiation_sufficient_mids() {
        // 8 mids (own audio+video + 3 pairs for peers), 1 slot used, 2 remote peers
        let all_mids = make_mids();
        let mut slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let own_a = Some(mid("0"));
        let own_v = Some(mid("1"));
        get_or_create_slot(
            pid(1),
            &mut slots,
            &all_mids,
            own_a,
            own_v,
            None,
            111,
            96,
            &no_watermarks(),
            false,
        );

        // 2 remote peers, 1 slot used, 1 free pair available → no deficit
        assert_eq!(needs_renegotiation(&all_mids, 2, &slots, 2), None);
    }

    #[test]
    fn test_needs_renegotiation_deficit() {
        // Only own mids + 1 slot pair. 3 remote peers but only 1 slot.
        let all_mids = vec![
            (mid("0"), MediaKind::Audio),
            (mid("1"), MediaKind::Video),
            (mid("2"), MediaKind::Audio),
            (mid("3"), MediaKind::Video),
        ];
        let slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();

        // 3 remote peers, 0 slots used, only 1 free pair → deficit = 2
        let deficit = needs_renegotiation(&all_mids, 2, &slots, 3);
        assert!(deficit.is_some());
        assert_eq!(deficit.unwrap(), 2);
    }

    #[test]
    fn test_needs_renegotiation_zero_peers() {
        let all_mids = make_mids();
        let slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        assert_eq!(needs_renegotiation(&all_mids, 2, &slots, 0), None);
    }

    #[test]
    fn test_media_buffer_cap() {
        // Verify the buffer cap constant is what we expect.
        assert_eq!(MEDIA_BUFFER_CAP, 500);
    }

    #[test]
    fn try_reserve_media_slot_caps_inflight() {
        let inflight = AtomicUsize::new(VIDEO_INFLIGHT_CAP - 1);
        // One slot left → reserve succeeds, now at cap.
        assert!(try_reserve_media_slot(&inflight, VIDEO_INFLIGHT_CAP));
        assert_eq!(inflight.load(Ordering::Relaxed), VIDEO_INFLIGHT_CAP);
        // At cap → reservation fails and the counter does not grow.
        assert!(!try_reserve_media_slot(&inflight, VIDEO_INFLIGHT_CAP));
        assert_eq!(inflight.load(Ordering::Relaxed), VIDEO_INFLIGHT_CAP);
    }

    #[test]
    fn fan_out_counts_forwarded_and_capped_packets() {
        let (open, mut open_rx) = test_peer();
        let (full, mut full_rx) = test_peer();
        full.video_inflight
            .store(VIDEO_INFLIGHT_CAP, Ordering::Relaxed);
        let (source, mut source_rx) = test_peer();
        let peers = HashMap::from([(pid(1), source), (pid(2), open), (pid(3), full)]);
        let counters = Counters::default();
        let media = || ForwardedMedia {
            seq_no: 1,
            time: 0,
            marker: false,
            payload: Bytes::from_static(b"v"),
            is_audio: false,
            is_screen: false,
            source_pid: pid(1),
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        let mut last = HashMap::new();
        fan_out(&peers, &pid(1), false, &counters, &mut last, media);
        fan_out(&peers, &pid(1), false, &counters, &mut last, media);
        let stats = counters.snapshot(0, 0);
        assert_eq!(stats.packets_forwarded, 2);
        assert_eq!(stats.packets_dropped, 2);
        assert!(matches!(open_rx.try_recv(), Ok(PeerCmd::Media(_))));
        assert!(full_rx.try_recv().is_err());
        assert_eq!(keyframe_requests(&mut source_rx), 1);
        assert!(source_rx.try_recv().is_err());
    }

    #[test]
    fn fan_out_drop_requests_one_keyframe_per_receiver_and_source_each_second() {
        let (full, _full_rx) = test_peer();
        let (other, _other_rx) = test_peer();
        full.video_inflight
            .store(VIDEO_INFLIGHT_CAP, Ordering::Relaxed);
        other
            .video_inflight
            .store(VIDEO_INFLIGHT_CAP, Ordering::Relaxed);
        let (source, mut source_rx) = test_peer();
        let peers = HashMap::from([(pid(1), source), (pid(2), full), (pid(3), other)]);
        let counters = Counters::default();
        let media = || ForwardedMedia {
            seq_no: 1,
            time: 0,
            marker: false,
            payload: Bytes::from_static(b"v"),
            is_audio: false,
            is_screen: false,
            source_pid: pid(1),
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        let mut last = HashMap::new();
        for _ in 0..100 {
            fan_out(&peers, &pid(1), false, &counters, &mut last, media);
        }
        let mut requesters = Vec::new();
        while let Ok(PeerCmd::RequestKeyframe {
            from: KeyframeRequester::Server(receiver),
        }) = source_rx.try_recv()
        {
            requesters.push(receiver);
        }
        requesters.sort_by_key(|id| id.to_string());
        assert_eq!(requesters, vec![pid(2), pid(3)]);
        assert_eq!(counters.snapshot(0, 0).packets_dropped, 200);
    }

    #[test]
    fn fan_out_audio_drop_requests_no_keyframe() {
        let (full, _full_rx) = test_peer();
        full.audio_inflight
            .store(AUDIO_INFLIGHT_CAP, Ordering::Relaxed);
        let (source, mut source_rx) = test_peer();
        let peers = HashMap::from([(pid(1), source), (pid(2), full)]);
        let counters = Counters::default();
        let media = || ForwardedMedia {
            seq_no: 1,
            time: 0,
            marker: false,
            payload: Bytes::from_static(b"a"),
            is_audio: true,
            is_screen: false,
            source_pid: pid(1),
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        fan_out(&peers, &pid(1), true, &counters, &mut HashMap::new(), media);
        assert!(source_rx.try_recv().is_err());
    }

    #[test]
    fn audio_and_video_backpressure_are_independent() {
        let audio = AtomicUsize::new(0);
        let video = AtomicUsize::new(VIDEO_INFLIGHT_CAP); // video saturated
                                                          // Video is at cap → reservation fails.
        assert!(!try_reserve_media_slot(&video, VIDEO_INFLIGHT_CAP));
        // Audio is independent and still has capacity.
        assert!(try_reserve_media_slot(&audio, AUDIO_INFLIGHT_CAP));
        assert_eq!(audio.load(Ordering::Relaxed), 1);
    }

    // ── E2E: write_forwarded_rtp with real Rtc ──────────────────────

    use str0m::media::Direction;
    use str0m::RtcConfig;

    /// Build a "browser" Rtc and a "server" Rtc, exchange SDP, and return
    /// the server Rtc + parsed mids + negotiated PTs.
    fn setup_server_rtc(
        audio_count: usize,
        video_count: usize,
    ) -> (str0m::Rtc, Vec<(Mid, MediaKind)>, u8, u8) {
        // Browser side: create offer with N audio + M video transceivers.
        let mut browser = str0m::Rtc::builder().set_rtp_mode(true).build();

        let mut changes = browser.sdp_api();
        for _ in 0..audio_count {
            changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        }
        for _ in 0..video_count {
            changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
        }
        let (offer, _pending) = changes.apply().unwrap();

        // Patch the offer SDP directions (like the SFU does).
        let offer_sdp = offer.to_sdp_string();
        let patched_sdp = patch_sdp_directions(&offer_sdp);

        // Server side: accept the offer.
        let mut server = RtcConfig::new().set_rtp_mode(true).build();

        let offer = str0m::change::SdpOffer::from_sdp_string(&patched_sdp).unwrap();
        let answer = server.sdp_api().accept_offer(offer).unwrap();
        let answer_sdp = answer.to_sdp_string();

        let mids = parse_mids_from_sdp(&answer_sdp);
        let (audio_pt, video_pt) = parse_pts_from_sdp(&answer_sdp);

        (
            server,
            mids,
            audio_pt.unwrap_or(111),
            video_pt.unwrap_or(96),
        )
    }

    #[test]
    fn test_stream_tx_available_for_all_pool_mids() {
        // Simulate 2 audio + 3 video (own + 1 peer slot).
        let (mut server, mids, _audio_pt, _video_pt) = setup_server_rtc(2, 3);

        assert_eq!(mids.len(), 5, "expected 2 audio + 3 video mids");
        assert_eq!(mids[0].1, MediaKind::Audio);
        assert_eq!(mids[1].1, MediaKind::Audio);
        assert_eq!(mids[2].1, MediaKind::Video);
        assert_eq!(mids[3].1, MediaKind::Video);
        assert_eq!(mids[4].1, MediaKind::Video);

        // Verify that stream_tx_by_mid works for ALL mids (not just own).
        let mut api = server.direct_api();
        for (mid, _kind) in &mids {
            assert!(
                api.stream_tx_by_mid(*mid, None).is_some(),
                "stream_tx_by_mid returned None for mid {mid:?} — \
                 RTP forwarding would silently fail"
            );
        }
    }

    #[test]
    fn test_stream_tx_available_for_large_pool() {
        // Simulate a 5-peer call: 5 audio + 5 video mids.
        let (mut server, mids, _audio_pt, _video_pt) = setup_server_rtc(5, 5);

        assert_eq!(mids.len(), 10);

        let mut api = server.direct_api();
        for (mid, _kind) in &mids {
            assert!(
                api.stream_tx_by_mid(*mid, None).is_some(),
                "stream_tx_by_mid returned None for mid {mid:?}"
            );
        }
    }

    #[test]
    fn test_write_forwarded_rtp_succeeds_for_pool_mid() {
        // Set up server with 2 audio + 3 video (own + 1 pool slot).
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(2, 3);

        let own_audio_mid = Some(mids[0].0);
        let own_video_mid = Some(mids[2].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let source = pid(42);
        let media = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: source,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };

        // This should create a slot and successfully write RTP.
        write_forwarded_rtp(
            &mut server,
            &media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );

        assert_eq!(source_slots.len(), 1, "slot should have been created");
        assert_eq!(rtp_tx_count, 1, "RTP packet should have been forwarded");
    }

    #[test]
    fn test_write_forwarded_rtp_audio_and_video() {
        // 2 audio + 3 video: own = audio[0]+video[0], pool = audio[1]+video[1,2]
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(2, 3);

        let own_audio_mid = Some(mids[0].0);
        let own_video_mid = Some(mids[2].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;
        let source = pid(42);

        // Send audio packet.
        let audio_media = ForwardedMedia {
            seq_no: 1,
            time: 48000,
            marker: false,
            payload: Bytes::from(vec![0u8; 50]),
            is_audio: true,
            is_screen: false,
            source_pid: source,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &audio_media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );
        assert_eq!(rtp_tx_count, 1, "audio RTP should be forwarded");

        // Send video packet.
        let video_media = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: source,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &video_media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );
        assert_eq!(rtp_tx_count, 2, "video RTP should be forwarded");
    }

    #[test]
    fn test_write_forwarded_rtp_two_sources() {
        // Verify two different sources get different mids and both forward OK.
        // 3 audio + 4 video: own = audio[0]+video[0], pool = 2 pairs for 2 sources.
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(3, 4);

        let own_audio_mid = Some(mids[0].0);
        // First video mid
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let source1 = pid(1);
        let source2 = pid(2);

        // Source 1 sends video.
        let m1 = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: source1,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &m1,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );
        assert_eq!(rtp_tx_count, 1);

        // Source 2 sends video.
        let m2 = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: source2,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &m2,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );
        assert_eq!(rtp_tx_count, 2, "second source RTP should be forwarded");

        // Verify they got different mids.
        let s1 = source_slots.get(&source1).unwrap();
        let s2 = source_slots.get(&source2).unwrap();
        assert_ne!(
            s1.video_mid, s2.video_mid,
            "sources must use different video mids"
        );
        assert_ne!(
            s1.audio_mid, s2.audio_mid,
            "sources must use different audio mids"
        );
    }

    #[test]
    fn test_write_forwarded_rtp_sequence_increments() {
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(2, 3);

        let own_audio_mid = Some(mids[0].0);
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;
        let source = pid(42);

        for i in 0..5 {
            let media = ForwardedMedia {
                seq_no: i,
                time: 90000 + i as u32 * 3000,
                marker: false,
                payload: Bytes::from(vec![0u8; 100]),
                is_audio: false,
                is_screen: false,
                source_pid: source,
                wallclock: Instant::now(),
                ext_vals: Arc::new(ExtensionValues::default()),
            };
            write_forwarded_rtp(
                &mut server,
                &media,
                &mut source_slots,
                &mut rtp_tx_count,
                &mids,
                own_audio_mid,
                own_video_mid,
                None,
                audio_pt,
                video_pt,
                &no_watermarks(),
            );
        }

        assert_eq!(rtp_tx_count, 5, "all 5 packets should be forwarded");
        let slot = source_slots.get(&source).unwrap();
        assert_eq!(
            slot.video_tx_seq, 5,
            "sequence counter should track packet count"
        );
    }

    #[test]
    fn test_write_forwarded_rtp_no_slot_when_pool_exhausted() {
        // Only 1 audio + 1 video = own mids only, no pool for forwarding.
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(1, 1);

        let own_audio_mid = Some(mids[0].0);
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let media = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: pid(42),
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );

        assert_eq!(rtp_tx_count, 0, "no RTP forwarded when pool exhausted");
        assert!(source_slots.is_empty(), "no slot created when no free mids");
    }

    #[tokio::test]
    async fn test_renegotiation_adds_pool_mids() {
        // Start with 1 audio + 1 video (no pool).
        let (mut server, initial_mids, _audio_pt, _video_pt) = setup_server_rtc(1, 1);
        assert_eq!(initial_mids.len(), 2);

        // Simulate renegotiation: browser adds more transceivers.
        let mut browser = str0m::Rtc::builder().set_rtp_mode(true).build();
        let mut changes = browser.sdp_api();
        // 2 audio + 4 video (original + pool for 1 peer).
        for _ in 0..2 {
            changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        }
        for _ in 0..4 {
            changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
        }
        let (offer, _) = changes.apply().unwrap();
        let offer_sdp = offer.to_sdp_string();
        let patched = patch_sdp_directions(&offer_sdp);

        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let test_pid = pid(99);
        let mut all_mids = initial_mids;
        let new_mids = handle_renegotiation(
            &mut server,
            &socket,
            &test_pid,
            patched,
            reply_tx,
            &mut all_mids,
            &Counters::default(),
        );

        assert!(
            !new_mids.is_empty(),
            "renegotiation should produce new mids"
        );
        assert!(
            all_mids.len() > 2,
            "all_mids should grow after renegotiation: got {}",
            all_mids.len()
        );

        // Verify reply was sent.
        let answer_sdp = reply_rx.await.unwrap();
        assert!(
            !answer_sdp.is_empty(),
            "renegotiation should produce an SDP answer"
        );

        // Verify TX streams exist for ALL mids (including new ones).
        let mut api = server.direct_api();
        for (mid, _kind) in &all_mids {
            assert!(
                api.stream_tx_by_mid(*mid, None).is_some(),
                "stream_tx_by_mid returned None for mid {mid:?} after renegotiation"
            );
        }
    }

    // ── Reconnection: stale slot cleanup ────────────────────────────

    #[test]
    fn test_stale_slot_cleared_allows_fresh_forwarding_on_reconnect() {
        // Simulate: User1 (receiver) has a slot for User2 (source).
        // User2 disconnects → slot must be cleared with watermarks saved.
        // User2 reconnects → fresh slot created with seq continuing from watermark.
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(3, 5);

        let own_audio_mid = Some(mids[0].0);
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut mid_seq_watermark: HashMap<Mid, u64> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let user2 = pid(2);

        // User2 sends video → slot created.
        let media = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: user2,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &mid_seq_watermark,
        );
        assert_eq!(rtp_tx_count, 1);
        assert!(source_slots.contains_key(&user2));
        let old_video_mid = source_slots.get(&user2).unwrap().video_mid;

        // User2 disconnects → save watermarks, then remove slot.
        let slot = source_slots.remove(&user2).unwrap();
        mid_seq_watermark.insert(slot.audio_mid, slot.audio_tx_seq);
        mid_seq_watermark.insert(slot.video_mid, slot.video_tx_seq);

        // User2 reconnects → sends video again.
        let media2 = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: user2,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &media2,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &mid_seq_watermark,
        );
        assert_eq!(rtp_tx_count, 2, "RTP should be forwarded after reconnect");

        // The new slot reuses the same mid.
        let new_video_mid = source_slots.get(&user2).unwrap().video_mid;
        assert_eq!(
            old_video_mid, new_video_mid,
            "reconnected peer reuses freed mid"
        );
        // Seq counter should continue from watermark (1), not restart at 0.
        assert_eq!(
            source_slots.get(&user2).unwrap().video_tx_seq,
            2,
            "seq should continue from watermark after reconnect"
        );
    }

    #[test]
    fn test_sequence_continuity_after_reconnect() {
        // Verify that sequence numbers continue monotonically across
        // disconnect/reconnect, preventing SRTP anti-replay rejection.
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(3, 5);

        let own_audio_mid = Some(mids[0].0);
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut mid_seq_watermark: HashMap<Mid, u64> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let user2 = pid(2);

        // User2 sends 10 video packets.
        for i in 0..10 {
            let media = ForwardedMedia {
                seq_no: i,
                time: 90000 + i as u32 * 3000,
                marker: false,
                payload: Bytes::from(vec![0u8; 100]),
                is_audio: false,
                is_screen: false,
                source_pid: user2,
                wallclock: Instant::now(),
                ext_vals: Arc::new(ExtensionValues::default()),
            };
            write_forwarded_rtp(
                &mut server,
                &media,
                &mut source_slots,
                &mut rtp_tx_count,
                &mids,
                own_audio_mid,
                own_video_mid,
                None,
                audio_pt,
                video_pt,
                &mid_seq_watermark,
            );
        }
        assert_eq!(rtp_tx_count, 10);
        assert_eq!(source_slots.get(&user2).unwrap().video_tx_seq, 10);

        // Simulate PeerLeft: save watermarks, remove slot.
        let slot = source_slots.remove(&user2).unwrap();
        mid_seq_watermark.insert(slot.audio_mid, slot.audio_tx_seq);
        mid_seq_watermark.insert(slot.video_mid, slot.video_tx_seq);

        // User2 reconnects and sends 1 packet.
        let media = ForwardedMedia {
            seq_no: 1,
            time: 90000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: user2,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &mid_seq_watermark,
        );
        assert_eq!(rtp_tx_count, 11);
        // Sequence must continue from 10 (the watermark), now at 11.
        assert_eq!(
            source_slots.get(&user2).unwrap().video_tx_seq,
            11,
            "sequence should continue from watermark, not restart at 0"
        );
    }

    #[test]
    fn test_two_sources_one_leaves_other_unaffected() {
        // User2 and User3 both have slots. User2 leaves.
        // User3's slot must be unaffected.
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(3, 5);

        let own_audio_mid = Some(mids[0].0);
        let first_video_idx = mids
            .iter()
            .position(|(_, k)| matches!(k, MediaKind::Video))
            .unwrap();
        let own_video_mid = Some(mids[first_video_idx].0);

        let mut source_slots: HashMap<ParticipantId, SourceSlot> = HashMap::new();
        let mut rtp_tx_count: u64 = 0;

        let user2 = pid(2);
        let user3 = pid(3);

        // Both sources send video.
        for source in [user2, user3] {
            let media = ForwardedMedia {
                seq_no: 1,
                time: 90000,
                marker: true,
                payload: Bytes::from(vec![0u8; 100]),
                is_audio: false,
                is_screen: false,
                source_pid: source,
                wallclock: Instant::now(),
                ext_vals: Arc::new(ExtensionValues::default()),
            };
            write_forwarded_rtp(
                &mut server,
                &media,
                &mut source_slots,
                &mut rtp_tx_count,
                &mids,
                own_audio_mid,
                own_video_mid,
                None,
                audio_pt,
                video_pt,
                &no_watermarks(),
            );
        }
        assert_eq!(source_slots.len(), 2);
        let user3_video_mid = source_slots.get(&user3).unwrap().video_mid;

        // User2 leaves.
        source_slots.remove(&user2);
        assert_eq!(source_slots.len(), 1);

        // User3 still forwards fine.
        let media = ForwardedMedia {
            seq_no: 2,
            time: 93000,
            marker: false,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: user3,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        };
        write_forwarded_rtp(
            &mut server,
            &media,
            &mut source_slots,
            &mut rtp_tx_count,
            &mids,
            own_audio_mid,
            own_video_mid,
            None,
            audio_pt,
            video_pt,
            &no_watermarks(),
        );
        assert_eq!(rtp_tx_count, 3, "user3 RTP should still forward");
        assert_eq!(
            source_slots.get(&user3).unwrap().video_mid,
            user3_video_mid,
            "user3 slot unchanged after user2 left"
        );
    }

    // ── pending media staleness ─────────────────────────────────────

    #[test]
    fn pending_media_staleness_threshold() {
        let now = Instant::now();
        // A 2s-old packet is stale.
        assert!(is_pending_media_stale(now - Duration::from_secs(2), now));
        // A 100ms-old packet is fresh.
        assert!(!is_pending_media_stale(
            now - Duration::from_millis(100),
            now
        ));
    }

    #[cfg(feature = "recording")]
    #[tokio::test]
    async fn tap_audio_keeps_pid_ssrc_timestamp_and_shares_the_payload() {
        use crate::sfu::tap::{IngestMsg, TapSender};
        let tap = RoomTap::default();
        let (tx, mut rx) = mpsc::channel(8);
        assert!(tap.install(TapSender::new(
            tx,
            Arc::new(crate::sfu::tap::TapDrops::default()),
            "room"
        )));
        let original = Bytes::copy_from_slice(b"opus-frame");
        tap_audio(&tap, pid(3), 0xdead_beef, 48_000, &original, Instant::now());
        match rx.try_recv() {
            Ok(IngestMsg::Packet(p)) => {
                assert_eq!(p.from, pid(3));
                assert_eq!(p.ssrc, 0xdead_beef);
                assert_eq!(p.rtp_ts, 48_000);
                assert_eq!(p.payload.as_ptr(), original.as_ptr());
            }
            _ => panic!("expected a tapped packet"),
        }
    }

    struct MediaLoop {
        cmd_tx: mpsc::UnboundedSender<PeerCmd>,
        source_rx: mpsc::UnboundedReceiver<PeerCmd>,
        ws_rx: mpsc::Receiver<String>,
        peers: Peers,
        counters: Arc<Counters>,
    }

    fn video_from(source: ParticipantId) -> PeerCmd {
        PeerCmd::Media(ForwardedMedia {
            seq_no: 1,
            time: 90_000,
            marker: true,
            payload: Bytes::from(vec![0u8; 100]),
            is_audio: false,
            is_screen: false,
            source_pid: source,
            wallclock: Instant::now(),
            ext_vals: Arc::new(ExtensionValues::default()),
        })
    }

    async fn spawn_media_loop() -> MediaLoop {
        spawn_media_loop_after(&[]).await
    }

    async fn spawn_media_loop_after(first: &[ParticipantId]) -> MediaLoop {
        let (mut server, mids, audio_pt, video_pt) = setup_server_rtc(2, 3);
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let local_addr = socket.local_addr().unwrap();
        let routes: RouteTable = Arc::default();
        let ice_ufrag = UfragRegistration::new(&routes, &mut server, pid(1), 0);
        let (source, source_rx) = test_peer();
        let peers: Peers = Arc::new(RwLock::new(HashMap::from([(pid(2), source)])));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ws_tx, ws_rx) = WsSink::channel(64);
        let counters = Arc::new(Counters::default());
        tokio::spawn(run_media(
            server,
            socket,
            local_addr,
            pid(1),
            cmd_rx,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicUsize::new(0)),
            ice_ufrag,
            Arc::clone(&peers),
            routes,
            audio_pt,
            video_pt,
            mids,
            ws_tx,
            "room".to_owned(),
            0,
            Arc::new(RoomTap::default()),
            Duration::from_secs(60),
            Arc::new(RoomSpeakers::default()),
            Arc::clone(&counters),
        ));
        for source in first {
            cmd_tx.send(video_from(*source)).unwrap();
        }
        cmd_tx.send(video_from(pid(2))).unwrap();
        MediaLoop {
            cmd_tx,
            source_rx,
            ws_rx,
            peers,
            counters,
        }
    }

    fn send_video(media: &MediaLoop, source: ParticipantId, count: usize) {
        for _ in 0..count {
            media.cmd_tx.send(video_from(source)).unwrap();
        }
    }

    async fn unrouted_reaches(counters: &Counters, expected: u64) {
        let reached = async {
            while counters.snapshot(0, 0).packets_unrouted < expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .expect("drops not counted");
    }

    fn keyframe_requests(rx: &mut mpsc::UnboundedReceiver<PeerCmd>) -> usize {
        let mut count = 0;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, PeerCmd::RequestKeyframe { .. }) {
                count += 1;
            }
        }
        count
    }

    #[tokio::test]
    async fn new_source_keyframe_retry_runs_under_constant_load() {
        let mut media = spawn_media_loop().await;
        let end = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < end {
            media.cmd_tx.send(PeerCmd::SetMuted(false)).unwrap();
            tokio::task::yield_now().await;
        }
        let requests = keyframe_requests(&mut media.source_rx);
        assert!(requests >= 4, "{requests}");
    }

    fn keyframe_from(source: ParticipantId) -> PeerCmd {
        PeerCmd::Media(ForwardedMedia {
            payload: Bytes::from(vec![0x10, 0x00, 0x00, 0x00]),
            ..match video_from(source) {
                PeerCmd::Media(media) => media,
                _ => unreachable!(),
            }
        })
    }

    async fn quiesce(media: &mut MediaLoop) {
        media.cmd_tx.send(keyframe_from(pid(2))).unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        keyframe_requests(&mut media.source_rx);
    }

    #[test]
    fn vp8_keyframe_start_detection() {
        assert!(is_vp8_keyframe_start(&[0x10, 0x00, 0x00]));
        assert!(!is_vp8_keyframe_start(&[0x10, 0x01, 0x00]));
        assert!(!is_vp8_keyframe_start(&[0x00, 0x00, 0x00]));
        assert!(!is_vp8_keyframe_start(&[0x11, 0x00, 0x00]));
        assert!(is_vp8_keyframe_start(&[0x90, 0x80, 0x12, 0x00]));
        assert!(is_vp8_keyframe_start(&[0x90, 0x80, 0x92, 0x34, 0x00]));
        assert!(!is_vp8_keyframe_start(&[0x90, 0x80, 0x92, 0x34, 0x01]));
        assert!(is_vp8_keyframe_start(&[
            0x90, 0xF0, 0x92, 0x34, 0x01, 0x02, 0x00
        ]));
        assert!(!is_vp8_keyframe_start(&[]));
        assert!(!is_vp8_keyframe_start(&[0x10]));
        assert!(!is_vp8_keyframe_start(&[0x90]));
        assert!(!is_vp8_keyframe_start(&[0x90, 0x80, 0x92]));
        assert!(!is_vp8_keyframe_start(&[
            0x90, 0xF0, 0x92, 0x34, 0x01, 0x02
        ]));
    }

    #[test]
    fn client_keyframe_requests_are_limited_per_requester() {
        let mut limiter = ClientKeyframeLimiter::default();
        let t0 = Instant::now();
        let accepted = (0..5)
            .filter(|i| limiter.allow(pid(7), t0 + Duration::from_millis(*i * 400)))
            .count();
        assert_eq!(accepted, 1);
        assert!(limiter.allow(pid(8), t0));
        assert!(limiter.allow(pid(7), t0 + CLIENT_KEYFRAME_INTERVAL));
        limiter.forget(&pid(7));
        assert!(limiter.allow(pid(7), t0 + CLIENT_KEYFRAME_INTERVAL));
        limiter.forget(&pid(8));
        assert_eq!(limiter.last.len(), 1);
    }

    #[tokio::test]
    async fn source_keyframe_retry_stops_after_a_keyframe_is_forwarded() {
        let mut media = spawn_media_loop().await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(keyframe_requests(&mut media.source_rx) >= 1);
        media.cmd_tx.send(keyframe_from(pid(2))).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        keyframe_requests(&mut media.source_rx);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(keyframe_requests(&mut media.source_rx), 0);
    }

    #[tokio::test]
    async fn renegotiation_without_new_mids_requests_no_keyframes() {
        let mut media = spawn_media_loop().await;
        quiesce(&mut media).await;
        let (reply_tx, reply_rx) = oneshot::channel();
        media
            .cmd_tx
            .send(PeerCmd::RenegotiationOffer {
                sdp: String::new(),
                reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(keyframe_requests(&mut media.source_rx), 0);
    }

    #[tokio::test]
    async fn idle_media_loop_does_not_spin_keyframe_retries() {
        let mut media = spawn_media_loop().await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let requests = keyframe_requests(&mut media.source_rx);
        assert!((4..=12).contains(&requests), "{requests}");
    }

    #[tokio::test]
    async fn media_from_a_source_outside_the_room_creates_no_slot() {
        let mut media = spawn_media_loop_after(&[pid(3)]).await;
        let mut routed = Vec::new();
        while let Ok(Some(json)) =
            tokio::time::timeout(Duration::from_millis(500), media.ws_rx.recv()).await
        {
            if let Ok(SdpMessage::SourceRouted { from, .. }) = serde_json::from_str(&json) {
                routed.push(from);
            }
        }
        assert_eq!(routed, vec![pid(2)]);
    }

    #[test]
    fn forward_drops_change_state_once_and_count_the_rest() {
        let counters = Counters::default();
        let mut drops = ForwardDrops::new(pid(1));
        let source = pid(2);

        assert!(drops.enter(source, Lane::Slot, DropCause::NoSlot, false, &counters));
        assert_eq!(counters.snapshot(0, 0).packets_unrouted, 0);
        for _ in 0..1_000 {
            assert!(!drops.enter(source, Lane::Slot, DropCause::NoSlot, true, &counters));
        }
        assert_eq!(counters.snapshot(0, 0).packets_unrouted, 1_000);
        assert_eq!(drops.streams.len(), 1);

        assert_eq!(drops.leave(source, Lane::Slot), Some(1_000));
        assert_eq!(drops.leave(source, Lane::Slot), None);
        assert!(drops.enter(source, Lane::Slot, DropCause::NoSlot, true, &counters));
    }

    #[test]
    fn forward_drops_track_each_source_and_stream_apart() {
        let counters = Counters::default();
        let mut drops = ForwardDrops::new(pid(1));
        let no_stream = DropCause::NoTxStream(mid("7"));

        assert!(drops.enter(pid(2), Lane::Video, no_stream, true, &counters));
        assert!(drops.enter(pid(3), Lane::Video, no_stream, true, &counters));
        assert!(drops.enter(pid(2), Lane::Audio, no_stream, true, &counters));
        assert!(!drops.enter(pid(2), Lane::Video, no_stream, true, &counters));
        assert!(drops.enter(pid(2), Lane::Video, DropCause::WriteFailed, true, &counters));

        // Audio that still flows does not end the video stream's state.
        assert_eq!(drops.leave(pid(2), Lane::Screen), None);
        assert_eq!(drops.leave(pid(2), Lane::Video), Some(1));
        drops.forget(pid(2));
        assert_eq!(drops.streams.len(), 1);
        assert_eq!(counters.snapshot(0, 0).packets_unrouted, 5);
    }

    #[test]
    fn write_forwarded_rtp_reports_why_a_packet_was_not_written() {
        let (mut server, mut mids, audio_pt, video_pt) = setup_server_rtc(1, 1);
        let own_audio_mid = Some(mids[0].0);
        let own_video_mid = Some(mids[1].0);
        let media = match video_from(pid(42)) {
            PeerCmd::Media(media) => media,
            _ => unreachable!(),
        };
        let mut slots = HashMap::new();
        let mut written = 0;
        let mut write = |server: &mut str0m::Rtc, mids: &[(Mid, MediaKind)]| {
            write_forwarded_rtp(
                server,
                &media,
                &mut slots,
                &mut written,
                mids,
                own_audio_mid,
                own_video_mid,
                None,
                audio_pt,
                video_pt,
                &no_watermarks(),
            )
        };

        assert!(matches!(write(&mut server, &mids), Forwarded::NoSlot));

        // Mids the Rtc never negotiated: a slot exists, its stream does not.
        mids.push((mid("x1"), MediaKind::Audio));
        mids.push((mid("x2"), MediaKind::Video));
        match write(&mut server, &mids) {
            Forwarded::NoTxStream(missing) => assert_eq!(missing, mid("x2")),
            other => panic!("expected NoTxStream, got {other:?}"),
        }
        assert_eq!(written, 0);
    }

    #[tokio::test]
    async fn media_without_a_slot_is_counted_once_its_buffer_is_full() {
        let media = spawn_media_loop().await;
        let (starved, _starved_rx) = test_peer();
        media.peers.write().await.insert(pid(3), starved);

        send_video(&media, pid(3), MEDIA_BUFFER_CAP);
        send_video(&media, pid(3), 40);
        unrouted_reaches(&media.counters, 40).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(media.counters.snapshot(0, 0).packets_unrouted, 40);
    }

    fn addr(n: u16) -> SocketAddr {
        SocketAddr::from(([203, 0, 113, 7], 10_000 + n))
    }

    fn fill_routes(routes: &mut SourceRoutes, counters: &Counters, t0: Instant) {
        for n in 0..MAX_ROUTES_PER_PARTICIPANT as u16 {
            assert!(routes.admit(addr(n), t0, true, counters));
        }
    }

    #[test]
    fn route_cap_refuses_the_next_source_and_counts_it() {
        let table: RouteTable = Arc::default();
        let counters = Counters::default();
        let mut routes = SourceRoutes::new(Arc::clone(&table), pid(1), 1);
        let t0 = Instant::now();
        fill_routes(&mut routes, &counters, t0);
        let extra = addr(900);

        for _ in 0..50 {
            assert!(!routes.admit(extra, t0 + Duration::from_secs(1), true, &counters));
        }
        assert_eq!(counters.snapshot(0, 0).route_refusals, 50);
        assert_eq!(routes.refused, Some(50));
        assert_eq!(table.routes_of(pid(1)), MAX_ROUTES_PER_PARTICIPANT);
        assert!(!table.contains(&extra));

        // Sources that already have a route keep working at the cap.
        assert!(routes.admit(addr(0), t0 + Duration::from_secs(2), false, &counters));
        assert_eq!(counters.snapshot(0, 0).route_refusals, 50);
    }

    #[test]
    fn idle_route_gives_its_place_to_a_new_source() {
        let table: RouteTable = Arc::default();
        let counters = Counters::default();
        let mut routes = SourceRoutes::new(Arc::clone(&table), pid(1), 1);
        let t0 = Instant::now();
        fill_routes(&mut routes, &counters, t0);

        // Every route but the first keeps receiving packets.
        let later = t0 + ROUTE_IDLE_TIMEOUT;
        for n in 1..MAX_ROUTES_PER_PARTICIPANT as u16 {
            assert!(routes.admit(addr(n), later - Duration::from_secs(1), false, &counters));
        }
        let moved = addr(900);
        assert!(!routes.admit(moved, later - Duration::from_millis(1), true, &counters));
        assert!(routes.admit(moved, later, true, &counters));

        assert_eq!(routes.refused, None);
        assert!(table.contains(&moved));
        assert!(!table.contains(&addr(0)));
        assert_eq!(table.routes_of(pid(1)), MAX_ROUTES_PER_PARTICIPANT);
        // The remaining routes are active: the next source has to wait.
        assert!(!routes.admit(addr(901), later, true, &counters));
    }

    #[test]
    fn route_replacements_are_bounded_until_an_ice_restart() {
        let table: RouteTable = Arc::default();
        let counters = Counters::default();
        let mut routes = SourceRoutes::new(Arc::clone(&table), pid(1), 1);
        let mut now = Instant::now();
        fill_routes(&mut routes, &counters, now);

        for n in 0..MAX_ROUTE_REPLACEMENTS as u16 {
            now += ROUTE_IDLE_TIMEOUT;
            assert!(routes.admit(addr(1_000 + n), now, true, &counters));
        }
        now += ROUTE_IDLE_TIMEOUT;
        assert!(!routes.admit(addr(5_000), now, true, &counters));
        assert_eq!(table.routes_of(pid(1)), MAX_ROUTES_PER_PARTICIPANT);

        routes.ice_restarted();
        assert!(routes.admit(addr(5_000), now, true, &counters));
        assert_eq!(table.routes_of(pid(1)), MAX_ROUTES_PER_PARTICIPANT);
    }

    #[test]
    fn routes_leave_the_table_with_their_media_task() {
        let table: RouteTable = Arc::default();
        let counters = Counters::default();
        let t0 = Instant::now();
        let mut old = SourceRoutes::new(Arc::clone(&table), pid(1), 1);
        let mut other = SourceRoutes::new(Arc::clone(&table), pid(2), 2);
        assert!(old.admit(addr(1), t0, true, &counters));
        assert!(old.admit(addr(2), t0, true, &counters));
        assert!(other.admit(addr(3), t0, true, &counters));

        // The participant offers again from one of its addresses.
        let mut new = SourceRoutes::new(Arc::clone(&table), pid(1), 3);
        assert!(new.admit(addr(2), t0, true, &counters));
        drop(old);

        assert!(!table.contains(&addr(1)));
        assert_eq!(table.participant_at(&addr(2)), Some(pid(1)));
        assert_eq!(table.participant_at(&addr(3)), Some(pid(2)));
        drop(new);
        drop(other);
        assert_eq!(table.by_addr.len(), 0);
    }

    #[test]
    fn known_source_claims_its_route_back_on_a_connectivity_check() {
        let table: RouteTable = Arc::default();
        let counters = Counters::default();
        let t0 = Instant::now();
        let mut routes = SourceRoutes::new(Arc::clone(&table), pid(1), 1);
        assert!(routes.admit(addr(1), t0, true, &counters));
        table.insert(addr(1), pid(2));

        assert!(routes.admit(addr(1), t0, false, &counters));
        assert_eq!(table.participant_at(&addr(1)), Some(pid(2)));
        assert!(routes.admit(addr(1), t0, true, &counters));
        assert_eq!(table.participant_at(&addr(1)), Some(pid(1)));
    }

    /// A server `Rtc` listening on `local_addr` and a connectivity check its
    /// ICE agent accepts, taken from a client `Rtc` that negotiated with it.
    fn server_rtc_and_binding_request(
        local_addr: SocketAddr,
    ) -> (str0m::Rtc, Vec<(Mid, MediaKind)>, Vec<u8>) {
        let mut client = str0m::Rtc::builder().set_rtp_mode(true).build();
        let mut changes = client.sdp_api();
        changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        changes.add_media(MediaKind::Video, Direction::SendRecv, None, None);
        let (offer, pending) = changes.apply().unwrap();

        let mut server = RtcConfig::new().set_rtp_mode(true).build();
        server.add_local_candidate(Candidate::host(local_addr, Protocol::Udp).unwrap());
        let answer = server.sdp_api().accept_offer(offer).unwrap();
        let mids = parse_mids_from_sdp(&answer.to_sdp_string());
        client.sdp_api().accept_answer(pending, answer).unwrap();

        let client_addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        client.add_local_candidate(Candidate::host(client_addr, Protocol::Udp).unwrap());
        client.add_remote_candidate(Candidate::host(local_addr, Protocol::Udp).unwrap());
        let mut now = Instant::now();
        for _ in 0..50 {
            client.handle_input(Input::Timeout(now)).unwrap();
            loop {
                match client.poll_output().unwrap() {
                    Output::Transmit(t) if t.destination == local_addr && is_stun(&t.contents) => {
                        return (server, mids, t.contents.to_vec());
                    }
                    Output::Timeout(_) => break,
                    _ => {}
                }
            }
            now += Duration::from_millis(50);
        }
        panic!("the client sent no connectivity check");
    }

    #[tokio::test]
    async fn source_past_the_route_cap_never_reaches_str0m() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let local_addr = socket.local_addr().unwrap();
        let (mut server, mids, check) = server_rtc_and_binding_request(local_addr);
        let routes: RouteTable = Arc::default();
        let ice_ufrag = UfragRegistration::new(&routes, &mut server, pid(1), 0);
        let counters = Arc::new(Counters::default());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ws_tx, _ws_rx) = WsSink::channel(8);
        let udp_inflight = Arc::new(AtomicUsize::new(0));
        tokio::spawn(run_media(
            server,
            socket,
            local_addr,
            pid(1),
            cmd_rx,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::clone(&udp_inflight),
            ice_ufrag,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::clone(&routes),
            111,
            96,
            mids,
            ws_tx,
            "r".into(),
            0,
            Arc::new(RoomTap::default()),
            Duration::from_secs(60),
            Arc::new(RoomSpeakers::default()),
            Arc::clone(&counters),
        ));

        // str0m answers a connectivity check it handled: a reply tells
        // whether the datagram reached it.
        let mut sources = Vec::new();
        for _ in 0..MAX_ROUTES_PER_PARTICIPANT + 1 {
            sources.push(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        }
        let mut reply = [0u8; 1500];
        for (n, source) in sources.iter().enumerate() {
            udp_inflight.fetch_add(1, Ordering::Relaxed);
            cmd_tx
                .send(PeerCmd::UdpPacket {
                    data: check.clone(),
                    source: source.local_addr().unwrap(),
                })
                .unwrap();
            let within_cap = n < MAX_ROUTES_PER_PARTICIPANT;
            let wait = Duration::from_millis(if within_cap { 5_000 } else { 300 });
            let answered = tokio::time::timeout(wait, source.recv_from(&mut reply))
                .await
                .is_ok();
            assert_eq!(answered, within_cap, "source {n}");
        }

        let refused = sources[MAX_ROUTES_PER_PARTICIPANT].local_addr().unwrap();
        assert!(!routes.contains(&refused));
        assert_eq!(routes.routes_of(pid(1)), MAX_ROUTES_PER_PARTICIPANT);
        assert_eq!(counters.snapshot(0, 0).route_refusals, 1);
    }

    #[test]
    fn missing_slots_are_asked_once_until_the_retry_delay() {
        let t0 = Instant::now();
        let mut requests = SlotRequests::default();
        assert!(!requests.check_due(t0));

        requests.deficit_changed();
        assert!(requests.check_due(t0));
        assert_eq!(requests.ask(1, t0), Some(1));
        // Every later packet of the starved source finds nothing to do.
        let soon = t0 + SLOT_REQUEST_RETRY - Duration::from_millis(1);
        assert!(!requests.check_due(soon));
        assert_eq!(requests.ask(1, soon), None);

        // A second source without a slot is asked for on top of the first.
        requests.deficit_changed();
        assert_eq!(requests.ask(2, soon), Some(1));
        assert_eq!(requests.outstanding, 2);

        // The client never offered: the whole deficit is asked again.
        let late = soon + SLOT_REQUEST_RETRY;
        assert!(requests.check_due(late));
        assert_eq!(requests.ask(2, late), Some(2));
        assert_eq!(requests.ask(2, late), None);
    }

    #[test]
    fn renegotiated_slots_are_no_longer_outstanding() {
        let t0 = Instant::now();
        let mut requests = SlotRequests::default();
        requests.asked(2, t0);

        // An offer that adds no audio and video pair answers nothing.
        requests.renegotiated(0);
        assert_eq!(requests.ask(2, t0), None);

        requests.renegotiated(1);
        assert!(requests.check_due(t0));
        assert_eq!(requests.ask(1, t0), None);
        assert_eq!(requests.ask(2, t0), Some(1));

        requests.renegotiated(5);
        assert_eq!(requests.outstanding, 0);
        assert!(!requests.expired(t0 + SLOT_REQUEST_RETRY));
    }

    fn slot_requests(ws_rx: &mut mpsc::Receiver<String>) -> Vec<u32> {
        let mut needed = Vec::new();
        while let Ok(json) = ws_rx.try_recv() {
            if let Ok(SdpMessage::RequestRenegotiation { needed_slots, .. }) =
                serde_json::from_str(&json)
            {
                needed.push(needed_slots);
            }
        }
        needed
    }

    #[tokio::test]
    async fn media_without_a_slot_asks_for_one_renegotiation_per_source() {
        let mut media = spawn_media_loop().await;
        let (third, _third_rx) = test_peer();
        let (fourth, _fourth_rx) = test_peer();
        media.peers.write().await.insert(pid(3), third);
        media.peers.write().await.insert(pid(4), fourth);

        send_video(&media, pid(3), MEDIA_BUFFER_CAP + 100);
        unrouted_reaches(&media.counters, 100).await;
        assert_eq!(slot_requests(&mut media.ws_rx), vec![1]);

        send_video(&media, pid(4), MEDIA_BUFFER_CAP + 100);
        send_video(&media, pid(3), 100);
        unrouted_reaches(&media.counters, 300).await;
        assert_eq!(slot_requests(&mut media.ws_rx), vec![1]);
    }

    #[tokio::test]
    async fn paused_source_video_is_not_written_while_another_source_is() {
        let media = spawn_media_loop().await;
        let (third, _third_rx) = test_peer();
        let (fourth, _fourth_rx) = test_peer();
        media.peers.write().await.insert(pid(3), third);
        media.peers.write().await.insert(pid(4), fourth);
        media
            .cmd_tx
            .send(PeerCmd::SetPausedSources([pid(3)].into_iter().collect()))
            .unwrap();

        send_video(&media, pid(3), MEDIA_BUFFER_CAP + 100);
        send_video(&media, pid(4), MEDIA_BUFFER_CAP + 100);
        unrouted_reaches(&media.counters, 100).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(media.counters.snapshot(0, 0).packets_unrouted, 100);
    }

    #[tokio::test]
    async fn resuming_a_paused_source_requests_a_keyframe_from_it() {
        let mut media = spawn_media_loop().await;
        let (third, mut third_rx) = test_peer();
        media.peers.write().await.insert(pid(3), third);
        media
            .cmd_tx
            .send(PeerCmd::SetPausedSources([pid(3)].into_iter().collect()))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(keyframe_requests(&mut third_rx), 0);

        media
            .cmd_tx
            .send(PeerCmd::SetPausedSources(Default::default()))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(keyframe_requests(&mut third_rx) >= 1);
        assert!(matches!(
            media.source_rx.try_recv(),
            Ok(PeerCmd::RequestKeyframe { .. }) | Err(_)
        ));
    }
}
