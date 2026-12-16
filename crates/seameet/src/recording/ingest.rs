use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use tokio::time::Instant;
use tracing::warn;
use uuid::Uuid;

use super::key::{chunk_key, ObjectKey};
use super::manifest::{
    rfc3339_millis, Chunk, Event, EventKind, Gap, Lease, Manifest, ManifestStatus, Presence,
    RecorderInfo, Segment, Track, TrackStatus,
};
use super::opus::{
    packet_samples, stream_serial, OggOpusWriter, FRAME_SAMPLES, SAMPLES_PER_MS, SILENCE_FRAME,
};
use super::storage::ShedTracks;
use crate::apps::{FrameDecryptor, FrameError};
use crate::domain::{ParticipantId, RecordingId, Role};
use crate::sfu::tap::{RosterSnapshot, TapDrops, TappedPacket};

pub(crate) trait Decrypt: Send + 'static {
    fn decrypt(&mut self, from: ParticipantId, frame: &[u8]) -> Result<Vec<u8>, FrameError>;

    fn request_key(&mut self, _from: ParticipantId) {}

    fn install_pending_keys(&mut self) {}
}

impl Decrypt for FrameDecryptor {
    fn decrypt(&mut self, from: ParticipantId, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
        FrameDecryptor::decrypt(self, from, frame)
    }

    fn request_key(&mut self, from: ParticipantId) {
        FrameDecryptor::request_key(self, from);
    }

    fn install_pending_keys(&mut self) {
        FrameDecryptor::install_pending_keys(self);
    }
}

pub(crate) const CHUNK_SAMPLES: u64 = 2_880_000;
pub(crate) const CHUNK_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const CHUNK_MAX_AGE: Duration = Duration::from_secs(60);
/// Above the 510 kbit/s an Opus stream can reach.
pub(crate) const TRACK_BYTES_PER_SEC: u64 = 64 * 1024;
pub(crate) const TRACK_BYTE_BURST: u64 = 10 * TRACK_BYTES_PER_SEC;
pub(crate) const MAX_TRACKS: usize = 256;
pub(crate) const UNDECRYPTABLE_AFTER: Duration = Duration::from_secs(10);
pub(crate) const KEY_REQUEST_EVERY: Duration = Duration::from_secs(5);
/// Shorter runs of failed frames are not worth a manifest entry.
pub(crate) const GAP_MIN_MS: u64 = 100;
pub(crate) const GAPS_PER_TRACK: usize = 64;
pub(crate) const RESYNC_MS: i64 = 1_000;
const RESYNC: u64 = RESYNC_MS.unsigned_abs();
pub(crate) const SEGMENT_CAP: usize = 10;
pub(crate) const SEGMENT_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const EVENTS_PER_TRACK: usize = 256;
pub(crate) const PRESENCE_PER_TRACK: usize = 64;
pub(crate) const MANIFEST_EVERY: Duration = Duration::from_secs(10);
/// The manifest is rewritten this often even when nothing was uploaded, so
/// that a recovery pass can tell a live recording from an interrupted one.
pub(crate) const MANIFEST_HEARTBEAT: Duration = Duration::from_secs(30);

const TOKEN_COST: u64 = 1_000;
const TOKEN_CAP: u64 = 5_000;
const WARN_EVERY: Duration = Duration::from_secs(10);

pub(crate) struct RecordingMeta {
    pub id: RecordingId,
    pub instance: Uuid,
    pub room_id: String,
    pub started: Instant,
    pub started_utc: SystemTime,
    pub recorder: RecorderInfo,
    pub e2ee_required: bool,
    pub drops: Arc<TapDrops>,
    pub shed: Arc<ShedTracks>,
}

pub(crate) enum IngestOutput {
    Chunk {
        track: ParticipantId,
        key: ObjectKey,
        bytes: Bytes,
    },
    Manifest(Bytes),
    Undecryptable {
        participant: ParticipantId,
        display_name: Option<String>,
    },
    Dropped {
        participant: ParticipantId,
        display_name: Option<String>,
    },
}

type Closed = Vec<(ParticipantId, ObjectKey, Bytes)>;

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn signed_ms(from: Instant, to: Instant) -> i64 {
    let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
    if to >= from {
        ms(to - from)
    } else {
        -ms(from - to)
    }
}

struct Bucket {
    tokens: u64,
    refilled_at: Option<Instant>,
}

impl Bucket {
    fn new() -> Self {
        Self {
            tokens: TOKEN_CAP,
            refilled_at: None,
        }
    }

    fn refill(&mut self, at: Instant) {
        let next = match self.refilled_at {
            Some(last) if at > last => {
                let gained = millis(at - last);
                self.tokens = self.tokens.saturating_add(gained).min(TOKEN_CAP);
                if self.tokens == TOKEN_CAP {
                    at
                } else {
                    last + Duration::from_millis(gained)
                }
            }
            Some(last) => last,
            None => at,
        };
        self.refilled_at = Some(next);
    }

    fn empty(&mut self, at: Instant) -> bool {
        self.refill(at);
        self.tokens < TOKEN_COST
    }

    fn spend(&mut self, at: Instant) {
        self.refill(at);
        self.tokens = self.tokens.saturating_sub(TOKEN_COST);
    }
}

struct ByteBudget {
    bytes: u64,
    refilled_at: Option<Instant>,
}

impl ByteBudget {
    fn new() -> Self {
        Self {
            bytes: TRACK_BYTE_BURST,
            refilled_at: None,
        }
    }

    fn take(&mut self, len: usize, at: Instant) -> bool {
        match self.refilled_at {
            Some(last) if at > last => {
                let gained = (at - last).as_micros() * u128::from(TRACK_BYTES_PER_SEC) / 1_000_000;
                let gained = u64::try_from(gained).unwrap_or(u64::MAX);
                self.bytes = self.bytes.saturating_add(gained).min(TRACK_BYTE_BURST);
                self.refilled_at = Some(at);
            }
            Some(_) => {}
            None => self.refilled_at = Some(at),
        }
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        if len > self.bytes {
            return false;
        }
        self.bytes -= len;
        true
    }
}

struct DecryptGuard {
    bucket: Bucket,
    suspect: bool,
    failures: u64,
    suppressed: u64,
    warned_at: Option<Instant>,
}

impl DecryptGuard {
    fn new() -> Self {
        Self {
            bucket: Bucket::new(),
            suspect: false,
            failures: 0,
            suppressed: 0,
            warned_at: None,
        }
    }

    fn admit(&mut self, shared: &mut Bucket, at: Instant) -> bool {
        if self.bucket.empty(at) {
            return false;
        }
        if self.suspect {
            if shared.empty(at) {
                return false;
            }
            shared.spend(at);
        }
        true
    }

    fn pass(&mut self) {
        self.suspect = false;
    }

    fn fail(&mut self, shared: &mut Bucket, participant: ParticipantId, at: Instant) {
        self.bucket.spend(at);
        if !self.suspect {
            shared.spend(at);
            self.suspect = true;
        }
        self.failures += 1;
        let due = self
            .warned_at
            .is_none_or(|last| at.saturating_duration_since(last) >= WARN_EVERY);
        if due {
            warn!(
                %participant,
                failures = self.failures,
                suppressed = self.suppressed,
                "frames failed authentication"
            );
            self.warned_at = Some(at);
            self.suppressed = 0;
        } else {
            self.suppressed += 1;
        }
    }
}

struct SegmentLimit {
    started: VecDeque<Instant>,
    refused: u64,
    warned_at: Option<Instant>,
}

impl SegmentLimit {
    fn new() -> Self {
        Self {
            started: VecDeque::new(),
            refused: 0,
            warned_at: None,
        }
    }

    fn admit(&mut self, participant: ParticipantId, at: Instant) -> bool {
        while self
            .started
            .front()
            .is_some_and(|first| at.saturating_duration_since(*first) >= SEGMENT_WINDOW)
        {
            self.started.pop_front();
        }
        if self.started.len() < SEGMENT_CAP {
            self.started.push_back(at);
            return true;
        }
        self.refused += 1;
        let due = self
            .warned_at
            .is_none_or(|last| at.saturating_duration_since(last) >= WARN_EVERY);
        if due {
            warn!(
                %participant,
                refused = self.refused,
                "too many new recording segments, audio appended to the current one"
            );
            self.warned_at = Some(at);
        }
        false
    }
}

/// A run of frames that failed to decrypt, open until one decrypts.
struct Failing {
    since: Instant,
    gap: Gap,
    warned: bool,
}

fn loses_audio(error: FrameError) -> bool {
    !matches!(error, FrameError::Replayed | FrameError::TooOld)
}

struct OpenChunk {
    writer: OggOpusWriter,
    opened_at: Instant,
}

struct SegmentState {
    ssrc: u32,
    index: u32,
    last_rtp: u32,
    last_at: Instant,
    anchor_at: Instant,
    elapsed: u64,
    start_ms: u64,
    floor_ms: u64,
    last_ms: u64,
    chunk: u32,
    cursor: u64,
    open: Option<OpenChunk>,
}

struct TrackState {
    pid: ParticipantId,
    display_name: Option<String>,
    role: Role,
    e2ee: bool,
    described: bool,
    present: bool,
    audio_muted: bool,
    presence: Vec<Presence>,
    events: usize,
    first_e2ee_at: Option<Instant>,
    first_decrypted_ms: Option<u64>,
    failing: Option<Failing>,
    gaps: Vec<Gap>,
    key_requested_at: Option<Instant>,
    guard: DecryptGuard,
    limit: SegmentLimit,
    budget: ByteBudget,
    dropped: bool,
    packets: u64,
    discarded: u64,
    segments: Vec<Segment>,
    segment: Option<SegmentState>,
    next_index: u32,
}

impl TrackState {
    fn new(pid: ParticipantId) -> Self {
        Self {
            pid,
            display_name: None,
            role: Role::Member,
            e2ee: false,
            described: false,
            present: false,
            audio_muted: false,
            presence: Vec::new(),
            events: 0,
            first_e2ee_at: None,
            first_decrypted_ms: None,
            failing: None,
            gaps: Vec::new(),
            key_requested_at: None,
            guard: DecryptGuard::new(),
            limit: SegmentLimit::new(),
            budget: ByteBudget::new(),
            dropped: false,
            packets: 0,
            discarded: 0,
            segments: Vec::new(),
            segment: None,
            next_index: 0,
        }
    }

    fn undecryptable(&self) -> bool {
        self.first_e2ee_at.is_some() && self.first_decrypted_ms.is_none()
    }

    fn check_undecryptable(&mut self, at: Instant) -> Option<IngestOutput> {
        let failing = self.failing.as_mut()?;
        if failing.warned || at.saturating_duration_since(failing.since) < UNDECRYPTABLE_AFTER {
            return None;
        }
        failing.warned = true;
        Some(IngestOutput::Undecryptable {
            participant: self.pid,
            display_name: self.display_name.clone(),
        })
    }

    fn frame_lost(&mut self, t: u64, at: Instant) {
        match self.failing.as_mut() {
            Some(failing) => failing.gap.to_ms = failing.gap.to_ms.max(t),
            None => {
                self.failing = Some(Failing {
                    since: at,
                    gap: Gap {
                        from_ms: t,
                        to_ms: t,
                    },
                    warned: false,
                });
            }
        }
    }

    /// Whether to ask the sender for its key again: at once for a key id the
    /// recorder never got, and after a first wait when it holds no key at
    /// all, which is the normal state while the key exchange completes.
    fn key_request_due(&mut self, error: FrameError, at: Instant) -> bool {
        let last = match (error, self.key_requested_at, &self.failing) {
            (FrameError::UnknownKeyId(_) | FrameError::NoKey, Some(last), _) => Some(last),
            (FrameError::UnknownKeyId(_), None, _) => None,
            (FrameError::NoKey, None, Some(failing)) => Some(failing.since),
            _ => return false,
        };
        let due = last.is_none_or(|last| at.saturating_duration_since(last) >= KEY_REQUEST_EVERY);
        if due {
            self.key_requested_at = Some(at);
        }
        due
    }

    fn end_gap(&mut self) {
        self.key_requested_at = None;
        let Some(Failing { gap, .. }) = self.failing.take() else {
            return;
        };
        if gap.to_ms - gap.from_ms < GAP_MIN_MS {
            return;
        }
        let full = self.gaps.len() >= GAPS_PER_TRACK;
        match self.gaps.last_mut() {
            Some(last) if full => last.to_ms = gap.to_ms,
            _ => self.gaps.push(gap),
        }
    }

    fn undecryptable_gaps(&self) -> Vec<Gap> {
        let open = self
            .failing
            .as_ref()
            .map(|failing| &failing.gap)
            .filter(|gap| gap.to_ms - gap.from_ms >= GAP_MIN_MS);
        self.gaps.iter().chain(open).cloned().collect()
    }

    fn drop_audio(&mut self, id: RecordingId, closed: &mut Closed) -> IngestOutput {
        self.dropped = true;
        self.close_chunk(id, closed);
        IngestOutput::Dropped {
            participant: self.pid,
            display_name: self.display_name.clone(),
        }
    }

    fn open_presence(&mut self, t: u64) {
        self.present = true;
        let full = self.presence.len() >= PRESENCE_PER_TRACK;
        match self.presence.last_mut() {
            Some(last) if full => last.to_ms = None,
            _ => self.presence.push(Presence {
                from_ms: t,
                to_ms: None,
            }),
        }
    }

    fn record(&mut self, events: &mut Vec<Event>, t: u64, kind: EventKind) {
        if self.events < EVENTS_PER_TRACK {
            events.push(event(t, kind, self.pid));
        } else if self.events == EVENTS_PER_TRACK {
            warn!(participant = %self.pid, "recording events capped");
        }
        self.events = self.events.saturating_add(1);
    }

    fn close_presence(&mut self, t: u64) {
        self.present = false;
        if let Some(last) = self.presence.last_mut() {
            if last.to_ms.is_none() {
                last.to_ms = Some(t);
            }
        }
    }

    fn chunk_opened_at(&self) -> Option<Instant> {
        Some(self.segment.as_ref()?.open.as_ref()?.opened_at)
    }

    fn close_chunk(&mut self, id: RecordingId, closed: &mut Closed) {
        let Some(seg) = self.segment.as_mut() else {
            return;
        };
        let Some(open) = seg.open.take() else {
            return;
        };
        let samples = open.writer.granule();
        let key = chunk_key(id, self.pid, seg.index, seg.chunk);
        seg.chunk += 1;
        match open.writer.finish() {
            Ok(bytes) => {
                if let Some(segment) = self.segments.last_mut() {
                    segment.chunks.push(Chunk {
                        key: key.clone(),
                        samples,
                    });
                }
                closed.push((self.pid, key, Bytes::from(bytes)));
            }
            Err(error) => warn!(%key, %error, "recording chunk could not be finished"),
        }
    }

    fn push(
        &mut self,
        id: RecordingId,
        packet: &[u8],
        samples: u32,
        at: Instant,
        closed: &mut Closed,
    ) {
        let serial = stream_serial(self.pid);
        let Some(seg) = self.segment.as_mut() else {
            return;
        };
        let open = seg.open.get_or_insert_with(|| OpenChunk {
            writer: OggOpusWriter::new(serial),
            opened_at: at,
        });
        if let Err(error) = open.writer.push(packet, samples) {
            warn!(%error, "recording packet could not be written");
            return;
        }
        if open.writer.granule() >= CHUNK_SAMPLES || open.writer.payload_bytes() >= CHUNK_MAX_BYTES
        {
            self.close_chunk(id, closed);
        }
    }

    fn start_segment(
        &mut self,
        id: RecordingId,
        ssrc: u32,
        t: u64,
        floor_ms: u64,
        at: Instant,
        closed: &mut Closed,
    ) {
        self.close_chunk(id, closed);
        let index = self.next_index;
        self.next_index += 1;
        self.segment = Some(SegmentState {
            ssrc,
            index,
            last_rtp: 0,
            last_at: at,
            anchor_at: at,
            elapsed: 0,
            start_ms: t,
            floor_ms,
            last_ms: t,
            chunk: 0,
            cursor: 0,
            open: None,
        });
        self.segments.push(Segment {
            index,
            start_ms: t,
            chunks: Vec::new(),
        });
    }

    fn reanchored(&self, packet: &TappedPacket, t: u64) -> Option<u64> {
        let seg = self.segment.as_ref()?;
        let d = i64::from(packet.rtp_ts.wrapping_sub(seg.last_rtp) as i32);
        let gap = t.saturating_sub(seg.last_ms) + RESYNC;
        let pos = if seg.ssrc == packet.ssrc && d > 0 && d.unsigned_abs() / SAMPLES_PER_MS <= gap {
            seg.elapsed + d.unsigned_abs()
        } else {
            t.saturating_sub(seg.start_ms) * SAMPLES_PER_MS
        };
        Some(pos.max(seg.cursor))
    }

    fn write(
        &mut self,
        id: RecordingId,
        packet: &TappedPacket,
        opus: &[u8],
        t: u64,
        closed: &mut Closed,
    ) -> Option<IngestOutput> {
        let Some(samples) = packet_samples(opus) else {
            self.discarded += 1;
            return None;
        };
        let at = packet.received_at;
        let advance = match self.segment.as_ref() {
            Some(seg) if seg.ssrc == packet.ssrc => {
                let d = i64::from(packet.rtp_ts.wrapping_sub(seg.last_rtp) as i32);
                let step = signed_ms(seg.last_at, at) - d / SAMPLES_PER_MS as i64;
                let stepped = step.abs() > RESYNC_MS;
                if d <= 0 && !stepped {
                    self.discarded += 1;
                    return None;
                }
                let elapsed = seg.elapsed + d.unsigned_abs();
                let drift = signed_ms(seg.anchor_at, at) - (elapsed / SAMPLES_PER_MS) as i64;
                if d <= 0 || stepped || drift > RESYNC_MS {
                    let delayed = d > 0 && step > RESYNC_MS;
                    Err(if delayed {
                        seg.last_ms
                    } else {
                        t.saturating_sub(RESYNC)
                    })
                } else {
                    Ok(elapsed)
                }
            }
            _ => Err(t.saturating_sub(RESYNC)),
        };
        let (pos, reset) = match advance {
            Ok(pos) => (pos, false),
            Err(floor_ms) if self.limit.admit(self.pid, at) => {
                self.start_segment(id, packet.ssrc, t, floor_ms, at, closed);
                (0, true)
            }
            Err(_) => match self.reanchored(packet, t) {
                Some(pos) => (pos, true),
                None => {
                    self.discarded += 1;
                    return None;
                }
            },
        };
        let seg = self.segment.as_mut()?;
        seg.last_rtp = packet.rtp_ts;
        seg.last_at = at;
        seg.last_ms = t;
        seg.ssrc = packet.ssrc;
        let start_ms = seg
            .start_ms
            .min(t.saturating_sub(pos / SAMPLES_PER_MS))
            .max(seg.floor_ms);
        let frames = pos.saturating_sub(seg.cursor) / FRAME_SAMPLES;
        let end = seg.cursor + frames * FRAME_SAMPLES + u64::from(samples);
        if start_ms + end / SAMPLES_PER_MS > t + RESYNC {
            self.discarded += 1;
            return None;
        }
        if !self.budget.take(opus.len(), at) {
            warn!(participant = %self.pid, "track over its byte rate, no longer recorded");
            self.discarded += 1;
            return Some(self.drop_audio(id, closed));
        }
        if let Some(anchor) = at.checked_sub(Duration::from_millis(pos / SAMPLES_PER_MS)) {
            seg.anchor_at = if reset {
                anchor
            } else {
                seg.anchor_at.min(anchor)
            };
        }
        seg.elapsed = pos;
        seg.start_ms = start_ms;
        seg.cursor = end;
        if let Some(segment) = self.segments.last_mut() {
            segment.start_ms = start_ms;
        }
        for _ in 0..frames {
            self.push(id, &SILENCE_FRAME, FRAME_SAMPLES as u32, at, closed);
        }
        self.push(id, opus, samples, at, closed);
        self.packets += 1;
        self.first_decrypted_ms.get_or_insert(t);
        None
    }

    fn to_track(&self, e2ee_required: bool, drops: &TapDrops) -> Track {
        Track {
            participant_id: self.pid,
            display_name: self.display_name.clone(),
            role: self.role,
            status: if self.dropped {
                TrackStatus::Dropped
            } else if self.undecryptable() {
                TrackStatus::Undecryptable
            } else {
                TrackStatus::Ok
            },
            e2ee: e2ee_required || self.e2ee || self.first_e2ee_at.is_some(),
            file: None,
            duration_ms: 0,
            first_decrypted_ms: self.first_decrypted_ms,
            presence: self.presence.clone(),
            packets: self.packets,
            discarded_packets: self.discarded,
            lost_ms: drops
                .of(self.pid)
                .saturating_mul(FRAME_SAMPLES / SAMPLES_PER_MS),
            undecryptable: self.undecryptable_gaps(),
            segments: self.segments.clone(),
        }
    }
}

pub(crate) struct Ingest<D: Decrypt> {
    decryptor: D,
    meta: RecordingMeta,
    tracks: BTreeMap<Uuid, TrackState>,
    events: Vec<Event>,
    last_ms: u64,
    failures: Bucket,
    capped: bool,
    dirty: bool,
    manifest_at: Instant,
}

fn track_of<'a>(
    tracks: &'a mut BTreeMap<Uuid, TrackState>,
    capped: &mut bool,
    pid: ParticipantId,
) -> Option<&'a mut TrackState> {
    let full = tracks.len() >= MAX_TRACKS;
    match tracks.entry(*pid.as_uuid()) {
        Entry::Occupied(known) => Some(known.into_mut()),
        Entry::Vacant(_) if full => {
            if !*capped {
                warn!(participant = %pid, "recording track limit reached, participant not recorded");
                *capped = true;
            }
            None
        }
        Entry::Vacant(free) => Some(free.insert(TrackState::new(pid))),
    }
}

impl<D: Decrypt> Ingest<D> {
    pub(crate) fn new(decryptor: D, meta: RecordingMeta) -> Self {
        Self {
            decryptor,
            manifest_at: meta.started,
            meta,
            tracks: BTreeMap::new(),
            events: Vec::new(),
            last_ms: 0,
            failures: Bucket::new(),
            capped: false,
            dirty: false,
        }
    }

    pub(crate) fn manifest_json(&self) -> Bytes {
        serde_json::to_vec(&self.snapshot())
            .map(Bytes::from)
            .unwrap_or_default()
    }

    pub(crate) fn on_packet(&mut self, packet: TappedPacket, out: &mut Vec<IngestOutput>) {
        let at = packet.received_at;
        let t = self.offset(at);
        let Some(track) = track_of(&mut self.tracks, &mut self.capped, packet.from) else {
            return;
        };
        if !track.described || track.dropped {
            track.discarded += 1;
            return;
        }
        let decrypted;
        let opus: &[u8] = if self.meta.e2ee_required || track.e2ee {
            track.first_e2ee_at.get_or_insert(at);
            if !track.guard.admit(&mut self.failures, at) {
                track.discarded += 1;
                if track.failing.is_some() {
                    track.frame_lost(t, at);
                    out.extend(track.check_undecryptable(at));
                }
                return;
            }
            match self.decryptor.decrypt(packet.from, &packet.payload) {
                Ok(plain) => {
                    track.guard.pass();
                    track.end_gap();
                    decrypted = plain;
                    &decrypted
                }
                Err(error) => {
                    if error == FrameError::Authentication {
                        track.guard.fail(&mut self.failures, packet.from, at);
                    }
                    track.discarded += 1;
                    if loses_audio(error) {
                        track.frame_lost(t, at);
                        if track.key_request_due(error, at) {
                            self.decryptor.request_key(packet.from);
                        }
                        out.extend(track.check_undecryptable(at));
                    }
                    return;
                }
            }
        } else {
            &packet.payload
        };
        let mut closed = Vec::new();
        let dropped = track.write(self.meta.id, &packet, opus, t, &mut closed);
        self.emit(closed, out);
        out.extend(dropped);
    }

    pub(crate) fn on_roster(&mut self, roster: RosterSnapshot, out: &mut Vec<IngestOutput>) {
        self.decryptor.install_pending_keys();
        let t = self.offset(roster.at);
        let mut seen = HashSet::with_capacity(roster.participants.len());
        for status in roster.participants {
            seen.insert(status.id);
            let Some(track) = track_of(&mut self.tracks, &mut self.capped, status.id) else {
                continue;
            };
            track.display_name = status.display_name;
            track.role = status.role;
            track.e2ee = status.e2ee;
            track.described = true;
            if !track.present {
                track.open_presence(t);
                track.record(&mut self.events, t, EventKind::Join);
                if status.audio_muted {
                    track.record(&mut self.events, t, EventKind::Mute);
                }
            } else if track.audio_muted != status.audio_muted {
                let kind = if status.audio_muted {
                    EventKind::Mute
                } else {
                    EventKind::Unmute
                };
                track.record(&mut self.events, t, kind);
            }
            track.audio_muted = status.audio_muted;
        }
        let mut closed = Vec::new();
        for track in self.tracks.values_mut() {
            if !track.dropped && self.meta.shed.contains(track.pid) {
                out.push(track.drop_audio(self.meta.id, &mut closed));
            }
            if track.present && !seen.contains(&track.pid) {
                track.close_presence(t);
                track.record(&mut self.events, t, EventKind::Leave);
                track.end_gap();
            }
            if track
                .chunk_opened_at()
                .is_some_and(|opened| roster.at.saturating_duration_since(opened) > CHUNK_MAX_AGE)
            {
                track.close_chunk(self.meta.id, &mut closed);
            }
            out.extend(track.check_undecryptable(roster.at));
        }
        self.emit(closed, out);
        self.flush(roster.at, out);
    }

    pub(crate) fn finish(mut self, at: Instant, out: &mut Vec<IngestOutput>) -> Manifest {
        let t = self.offset(at);
        let mut closed = Vec::new();
        for track in self.tracks.values_mut() {
            track.close_chunk(self.meta.id, &mut closed);
            track.close_presence(t);
        }
        self.emit(closed, out);
        let mut manifest = self.snapshot();
        manifest.ended_at = Some(rfc3339_millis(
            self.meta.started_utc + Duration::from_millis(self.last_ms),
        ));
        manifest.duration_ms = self.last_ms;
        manifest.lease = None;
        manifest
    }

    fn offset(&mut self, at: Instant) -> u64 {
        let t = millis(at.saturating_duration_since(self.meta.started));
        self.last_ms = self.last_ms.max(t);
        t
    }

    fn emit(&mut self, closed: Closed, out: &mut Vec<IngestOutput>) {
        self.dirty |= !closed.is_empty();
        out.extend(
            closed
                .into_iter()
                .map(|(track, key, bytes)| IngestOutput::Chunk { track, key, bytes }),
        );
    }

    fn flush(&mut self, at: Instant, out: &mut Vec<IngestOutput>) {
        let age = at.saturating_duration_since(self.manifest_at);
        if (self.dirty && age >= MANIFEST_EVERY) || age >= MANIFEST_HEARTBEAT {
            self.dirty = false;
            self.manifest_at = at;
            out.push(IngestOutput::Manifest(self.manifest_json()));
        }
    }

    fn snapshot(&self) -> Manifest {
        Manifest {
            version: 1,
            recording_id: self.meta.id,
            room_id: self.meta.room_id.clone(),
            status: ManifestStatus::Recording,
            started_at: rfc3339_millis(self.meta.started_utc),
            ended_at: None,
            duration_ms: self.last_ms,
            stop_reason: None,
            interrupted: false,
            recorder: self.meta.recorder.clone(),
            failure: None,
            dropped_packets: self.meta.drops.total(),
            tracks_capped: self.capped,
            tracks: self
                .tracks
                .values()
                .map(|track| track.to_track(self.meta.e2ee_required, &self.meta.drops))
                .collect(),
            events: self.events.clone(),
            lease: Some(Lease::new(self.meta.instance, SystemTime::now())),
        }
    }
}

fn event(t_ms: u64, kind: EventKind, participant_id: ParticipantId) -> Event {
    Event {
        t_ms,
        kind,
        participant_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Role;
    use crate::recording::manifest::{
        Chunk, EventKind, ManifestStatus, Presence, Track, TrackStatus,
    };
    use crate::recording::opus::{read_audio_packets, SILENCE_FRAME};
    use crate::signaling::message::ParticipantStatus;
    use std::collections::{HashMap, HashSet};
    use uuid::Uuid;

    #[derive(Default)]
    struct FakeDecryptor {
        keys: HashSet<ParticipantId>,
        key_ids: HashMap<ParticipantId, u8>,
        calls: HashMap<ParticipantId, usize>,
        requests: Vec<ParticipantId>,
        installs: usize,
    }

    impl Decrypt for FakeDecryptor {
        fn decrypt(&mut self, from: ParticipantId, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
            *self.calls.entry(from).or_default() += 1;
            let key_id = self.key_ids.get(&from).copied().unwrap_or(0);
            match frame.first().copied() {
                _ if !self.keys.contains(&from) => Err(FrameError::NoKey),
                Some(0xBA) => Err(FrameError::Authentication),
                Some(0xDD) => Err(FrameError::Replayed),
                Some(sealed_with) if sealed_with != key_id => {
                    Err(FrameError::UnknownKeyId(sealed_with))
                }
                _ => Ok(frame[1..].to_vec()),
            }
        }

        fn request_key(&mut self, from: ParticipantId) {
            self.requests.push(from);
        }

        fn install_pending_keys(&mut self) {
            self.installs += 1;
        }
    }

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(Uuid::from_u128(n))
    }

    fn a() -> ParticipantId {
        pid(0x0a)
    }

    fn b() -> ParticipantId {
        pid(0x0b)
    }

    fn opus(n: u8) -> Vec<u8> {
        vec![0x78, n]
    }

    fn sealed(n: u8) -> Vec<u8> {
        vec![0x00, 0x78, n]
    }

    fn sealed_with(key_id: u8, n: u8) -> Vec<u8> {
        vec![key_id, 0x78, n]
    }

    fn member(id: ParticipantId, e2ee: bool, audio_muted: bool) -> ParticipantStatus {
        ParticipantStatus {
            id,
            display_name: None,
            audio_muted,
            video_muted: false,
            screen_sharing: false,
            e2ee,
            role: Role::Member,
        }
    }

    struct Fixture {
        ingest: Ingest<FakeDecryptor>,
        base: Instant,
        out: Vec<IngestOutput>,
    }

    impl Fixture {
        fn new(e2ee_required: bool) -> Self {
            let base = Instant::now();
            let meta = RecordingMeta {
                id: RecordingId::random(),
                instance: Uuid::nil(),
                room_id: "room".into(),
                started: base,
                started_utc: SystemTime::UNIX_EPOCH,
                recorder: RecorderInfo {
                    app_id: pid(0xaa),
                    fingerprint: "12345".into(),
                },
                e2ee_required,
                drops: Arc::new(TapDrops::default()),
                shed: Arc::new(ShedTracks::default()),
            };
            Self {
                ingest: Ingest::new(FakeDecryptor::default(), meta),
                base,
                out: Vec::new(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.base + Duration::from_millis(ms)
        }

        fn pkt(
            &mut self,
            from: ParticipantId,
            ssrc: u32,
            rtp_ts: u32,
            at_ms: u64,
            payload: Vec<u8>,
        ) {
            let packet = TappedPacket {
                from,
                ssrc,
                rtp_ts,
                received_at: self.at(at_ms),
                payload: Bytes::from(payload),
            };
            self.ingest.on_packet(packet, &mut self.out);
        }

        fn roster(&mut self, at_ms: u64, participants: Vec<ParticipantStatus>) {
            let roster = RosterSnapshot {
                at: self.at(at_ms),
                participants,
            };
            self.ingest.on_roster(roster, &mut self.out);
        }

        fn add_key(&mut self, id: ParticipantId) {
            self.ingest.decryptor.keys.insert(id);
        }

        fn rotate_key(&mut self, id: ParticipantId, key_id: u8) {
            self.ingest.decryptor.key_ids.insert(id, key_id);
        }

        fn key_requests(&self) -> &[ParticipantId] {
            &self.ingest.decryptor.requests
        }

        fn e2ee(&mut self, from: ParticipantId, key_id: u8, range: std::ops::Range<u32>) {
            for i in range {
                let at = u64::from(i) * 20;
                self.pkt(from, 1, i * 960, at, sealed_with(key_id, i as u8));
            }
        }

        fn calls(&self, id: ParticipantId) -> usize {
            self.ingest.decryptor.calls.get(&id).copied().unwrap_or(0)
        }

        fn manifest(&self) -> Manifest {
            serde_json::from_slice(&self.ingest.manifest_json()).expect("manifest")
        }

        fn finish(self, at_ms: u64) -> (Manifest, Vec<IngestOutput>) {
            let at = self.at(at_ms);
            let mut out = self.out;
            let manifest = self.ingest.finish(at, &mut out);
            (manifest, out)
        }
    }

    fn track(m: &Manifest, id: ParticipantId) -> &Track {
        m.tracks
            .iter()
            .find(|t| t.participant_id == id)
            .expect("track")
    }

    fn chunks(out: &[IngestOutput]) -> Vec<(String, Vec<Vec<u8>>)> {
        out.iter()
            .filter_map(|o| match o {
                IngestOutput::Chunk { key, bytes, .. } => Some((
                    key.as_str().to_owned(),
                    read_audio_packets(bytes.clone()).expect("ogg"),
                )),
                _ => None,
            })
            .collect()
    }

    fn dropped(out: &[IngestOutput]) -> Vec<ParticipantId> {
        out.iter()
            .filter_map(|o| match o {
                IngestOutput::Dropped { participant, .. } => Some(*participant),
                _ => None,
            })
            .collect()
    }

    fn undecryptable(out: &[IngestOutput]) -> Vec<ParticipantId> {
        out.iter()
            .filter_map(|o| match o {
                IngestOutput::Undecryptable { participant, .. } => Some(*participant),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn clear_track_places_packets_on_rtp_time() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 0, opus(0));
        f.pkt(a(), 1, 960, 20, opus(1));
        f.pkt(a(), 1, 1920, 40, opus(2));
        f.pkt(a(), 1, 4800, 100, opus(3));
        let (m, out) = f.finish(200);
        let got = chunks(&out);
        assert_eq!(got.len(), 1);
        let s = SILENCE_FRAME.to_vec();
        assert_eq!(
            got[0].1,
            vec![opus(0), opus(1), opus(2), s.clone(), s, opus(3)]
        );
        let t = track(&m, a());
        assert_eq!(t.packets, 4);
        assert_eq!(t.segments[0].start_ms, 0);
    }

    #[test]
    fn segment_start_uses_least_delayed_packet() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 130, opus(0));
        f.pkt(a(), 1, 960, 120, opus(1));
        let (m, _) = f.finish(200);
        assert_eq!(track(&m, a()).segments[0].start_ms, 100);
    }

    #[test]
    fn rtp_timestamp_wraparound_is_continuous() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, u32::MAX - 959, 0, opus(0));
        f.pkt(a(), 1, 0, 20, opus(1));
        let (m, out) = f.finish(100);
        let t = track(&m, a());
        assert_eq!(t.segments.len(), 1);
        assert_eq!(t.packets, 2);
        assert_eq!(chunks(&out)[0].1, vec![opus(0), opus(1)]);
    }

    #[test]
    fn new_ssrc_starts_a_new_segment() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        for i in 0..=50u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, opus(i as u8));
        }
        f.roster(1250, vec![]);
        f.roster(5000, vec![member(a(), false, false)]);
        for i in 0..5u32 {
            f.pkt(
                a(),
                2,
                123_456 + i * 960,
                5000 + u64::from(i) * 20,
                opus(i as u8),
            );
        }
        let snapshot = f.manifest();
        assert_eq!(
            track(&snapshot, a()).presence,
            vec![
                Presence {
                    from_ms: 0,
                    to_ms: Some(1250)
                },
                Presence {
                    from_ms: 5000,
                    to_ms: None
                }
            ]
        );
        let events: Vec<_> = snapshot
            .events
            .iter()
            .map(|e| (e.t_ms, e.kind.clone()))
            .collect();
        assert_eq!(
            events,
            vec![
                (0, EventKind::Join),
                (1250, EventKind::Leave),
                (5000, EventKind::Join)
            ]
        );
        let (m, out) = f.finish(6000);
        let t = track(&m, a());
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[1].start_ms, 5000);
        let keys: Vec<_> = chunks(&out).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys.len(), 2);
        assert!(keys[0].ends_with("-0/00000.opus"), "{}", keys[0]);
        assert!(keys[1].ends_with("-1/00000.opus"), "{}", keys[1]);
    }

    #[test]
    fn rtp_stall_against_wall_clock_resegments() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 0, opus(0));
        f.pkt(a(), 1, 960, 20, opus(1));
        f.pkt(a(), 1, 1920, 3020, opus(2));
        let (m, _) = f.finish(4000);
        let t = track(&m, a());
        assert_eq!(t.segments.len(), 2);
        assert!(t.segments[1].start_ms >= 3000);
    }

    #[test]
    fn mute_events_follow_the_roster() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.roster(500, vec![member(a(), false, true)]);
        f.roster(900, vec![member(a(), false, false)]);
        let events: Vec<_> = f
            .manifest()
            .events
            .iter()
            .map(|e| (e.t_ms, e.kind.clone(), e.participant_id))
            .collect();
        assert_eq!(
            events,
            vec![
                (0, EventKind::Join, a()),
                (500, EventKind::Mute, a()),
                (900, EventKind::Unmute, a())
            ]
        );
    }

    #[test]
    fn chunks_rotate_every_60_seconds_of_audio() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        for i in 0..3001u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, opus(i as u8));
            let expected = usize::from(i >= 2999);
            assert_eq!(f.out.len(), expected, "after packet {}", i + 1);
        }
        let IngestOutput::Chunk { key, .. } = &f.out[0] else {
            panic!("expected a chunk");
        };
        assert!(key.as_str().ends_with("-0/00000.opus"));
        let manifest = f.ingest.manifest_json();
        let text = std::str::from_utf8(&manifest).expect("utf8");
        assert!(text.contains("\"status\":\"recording\""));
        let parsed: Manifest = serde_json::from_slice(&manifest).expect("manifest");
        assert_eq!(
            track(&parsed, a()).segments[0].chunks,
            vec![Chunk {
                key: key.clone(),
                samples: 2_880_000
            }]
        );
        let (m, out) = f.finish(61_000);
        let got = chunks(&out);
        assert_eq!(got.len(), 2);
        assert!(got[1].0.ends_with("-0/00001.opus"));
        assert_eq!(track(&m, a()).segments[0].chunks[1].samples, 960);
    }

    #[test]
    fn idle_chunk_is_closed_after_60_seconds_wall_clock() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        for i in 0..10u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, opus(i as u8));
        }
        assert!(f.out.is_empty());
        f.roster(61_000, vec![member(a(), false, false)]);
        assert_eq!(chunks(&f.out).len(), 1);
    }

    #[test]
    fn e2ee_frames_before_the_key_are_discarded() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        for i in 0..5u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, sealed(i as u8));
        }
        f.add_key(a());
        for i in 5..10u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, sealed(i as u8));
        }
        let (m, _) = f.finish(1000);
        let t = track(&m, a());
        assert_eq!(t.packets, 5);
        assert_eq!(t.discarded_packets, 5);
        assert_eq!(t.first_decrypted_ms, Some(100));
        assert_eq!(t.segments[0].start_ms, 100);
        assert!(t.e2ee);
    }

    fn undecryptable_for_12_seconds(f: &mut Fixture) {
        f.roster(0, vec![member(a(), true, false)]);
        for i in 0..=600u32 {
            let at = u64::from(i) * 20;
            let before = f.out.len();
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
            let fired = undecryptable(&f.out[before..]);
            if at == 10_000 {
                assert_eq!(fired, vec![a()]);
            } else {
                assert!(fired.is_empty(), "at {at}");
            }
        }
    }

    #[test]
    fn undecryptable_after_10_seconds_warns_once() {
        let mut f = Fixture::new(false);
        undecryptable_for_12_seconds(&mut f);
        let before = f.out.len();
        f.roster(12_500, vec![member(a(), true, false)]);
        f.roster(30_000, vec![member(a(), true, false)]);
        assert!(undecryptable(&f.out[before..]).is_empty());
        assert_eq!(undecryptable(&f.out), vec![a()]);
        let (m, _) = f.finish(31_000);
        assert_eq!(track(&m, a()).status, TrackStatus::Undecryptable);
    }

    #[test]
    fn late_key_turns_the_track_ok() {
        let mut f = Fixture::new(false);
        undecryptable_for_12_seconds(&mut f);
        f.add_key(a());
        f.pkt(a(), 1, 750 * 960, 15_000, sealed(0));
        let (m, _) = f.finish(16_000);
        let t = track(&m, a());
        assert_eq!(t.status, TrackStatus::Ok);
        assert_eq!(t.first_decrypted_ms, Some(15_000));
    }

    #[test]
    fn missed_rotation_is_reported_asked_for_and_listed() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        f.add_key(a());
        f.e2ee(a(), 0, 0..100);
        assert!(f.key_requests().is_empty());

        f.e2ee(a(), 1, 100..700);
        assert_eq!(f.key_requests(), [a(), a(), a()]);
        assert_eq!(undecryptable(&f.out), vec![a()]);
        let during = f.manifest();
        assert_eq!(track(&during, a()).status, TrackStatus::Ok);
        assert_eq!(
            track(&during, a()).undecryptable,
            vec![Gap {
                from_ms: 2_000,
                to_ms: 13_980
            }]
        );

        f.rotate_key(a(), 1);
        f.e2ee(a(), 1, 700..800);
        f.e2ee(a(), 2, 800..1_400);
        assert_eq!(f.key_requests().len(), 6);
        assert_eq!(undecryptable(&f.out), vec![a(), a()]);
        let (m, _) = f.finish(28_000);
        let t = track(&m, a());
        assert_eq!(t.status, TrackStatus::Ok);
        assert_eq!((t.packets, t.discarded_packets), (200, 1_200));
        assert_eq!(
            t.undecryptable,
            vec![
                Gap {
                    from_ms: 2_000,
                    to_ms: 13_980
                },
                Gap {
                    from_ms: 16_000,
                    to_ms: 27_980
                }
            ]
        );
    }

    #[test]
    fn a_key_is_asked_for_only_after_the_first_exchange_had_time() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        f.e2ee(a(), 0, 0..200);
        assert!(f.key_requests().is_empty());
        f.e2ee(a(), 0, 200..600);
        assert_eq!(f.key_requests(), [a(), a()]);
        f.add_key(a());
        f.e2ee(a(), 0, 600..650);
        let (m, _) = f.finish(13_000);
        assert_eq!(
            track(&m, a()).undecryptable,
            vec![Gap {
                from_ms: 0,
                to_ms: 11_980
            }]
        );
    }

    #[test]
    fn short_failures_and_replays_are_not_listed() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        f.add_key(a());
        f.e2ee(a(), 0, 0..50);
        f.e2ee(a(), 1, 50..53);
        f.e2ee(a(), 0, 53..100);
        for i in 100..700u32 {
            let at = u64::from(i) * 20;
            f.pkt(a(), 1, i * 960, at, vec![0xDD, 0x78, i as u8]);
        }
        assert!(undecryptable(&f.out).is_empty());
        let (m, _) = f.finish(14_000);
        assert!(track(&m, a()).undecryptable.is_empty());
        assert_eq!(track(&m, a()).discarded_packets, 603);
    }

    #[test]
    fn a_gap_ends_when_the_participant_leaves() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        f.add_key(a());
        f.e2ee(a(), 1, 0..100);
        f.roster(2_500, vec![]);
        f.roster(60_000, vec![member(a(), true, false)]);
        f.e2ee(a(), 1, 3_000..3_600);
        assert_eq!(undecryptable(&f.out), vec![a()]);
        let (m, _) = f.finish(72_000);
        assert_eq!(
            track(&m, a()).undecryptable,
            vec![
                Gap {
                    from_ms: 0,
                    to_ms: 1_980
                },
                Gap {
                    from_ms: 60_000,
                    to_ms: 71_980
                }
            ]
        );
    }

    #[test]
    fn gaps_are_bounded_per_track() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false)]);
        f.add_key(a());
        let cycles = GAPS_PER_TRACK as u32 + 10;
        for cycle in 0..cycles {
            f.e2ee(a(), 1, cycle * 20..cycle * 20 + 10);
            f.e2ee(a(), 0, cycle * 20 + 10..cycle * 20 + 20);
        }
        let (m, _) = f.finish(u64::from(cycles) * 400);
        let gaps = &track(&m, a()).undecryptable;
        assert_eq!(gaps.len(), GAPS_PER_TRACK);
        assert_eq!(gaps[0].from_ms, 0);
        assert_eq!(
            gaps.last().map(|g| g.to_ms),
            Some(u64::from(cycles - 1) * 400 + 180)
        );
    }

    #[test]
    fn pending_keys_are_installed_at_every_roster() {
        let mut f = Fixture::new(false);
        for t in [0, 250, 500] {
            f.roster(t, vec![member(a(), true, true)]);
        }
        assert_eq!(f.ingest.decryptor.installs, 3);
    }

    #[test]
    fn forged_frames_are_rate_limited_per_sender() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), true, false), member(b(), true, false)]);
        f.add_key(a());
        f.add_key(b());
        for i in 0..50u32 {
            let at = u64::from(i) * 19;
            f.pkt(b(), 2, i * 1920, at, vec![0xBA, 1]);
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
            f.pkt(b(), 2, i * 1920 + 960, at + 9, vec![0xBA, 2]);
        }
        assert!(f.calls(b()) <= 6, "{}", f.calls(b()));
        let m = f.manifest();
        assert_eq!(track(&m, a()).packets, 50);
        assert_eq!(track(&m, b()).discarded_packets, 100);
    }

    #[test]
    fn forged_frames_share_one_budget_per_recording() {
        let mut f = Fixture::new(false);
        let forgers = forgers(&mut f);
        for i in 0..50u32 {
            let at = u64::from(i) * 20;
            for (n, id) in (0u32..).zip(&forgers) {
                f.pkt(*id, 10 + n, i * 960, at, vec![0xBA, 1]);
            }
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
        }
        let forged: usize = forgers.iter().map(|id| f.calls(*id)).sum();
        assert!(forged <= forgers.len() + 6, "{forged}");
        assert_eq!(track(&f.manifest(), a()).packets, 50);
    }

    fn forgers(f: &mut Fixture) -> Vec<ParticipantId> {
        let forgers: Vec<ParticipantId> = (0x100..0x120).map(pid).collect();
        let mut roster = vec![member(a(), true, false)];
        roster.extend(forgers.iter().map(|id| member(*id, true, false)));
        f.roster(0, roster);
        f.add_key(a());
        for id in &forgers {
            f.add_key(*id);
        }
        forgers
    }

    #[test]
    fn forged_frames_stay_within_the_recording_budget_over_time() {
        let mut f = Fixture::new(false);
        let forgers = forgers(&mut f);
        for i in 0..500u32 {
            let at = u64::from(i) * 20;
            for (n, id) in (0u32..).zip(&forgers) {
                f.pkt(*id, 10 + n, i * 960, at, vec![0xBA, 1]);
            }
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
        }
        let forged: usize = forgers.iter().map(|id| f.calls(*id)).sum();
        assert!(forged <= forgers.len() + 6 + 10, "{forged}");
        assert_eq!(track(&f.manifest(), a()).packets, 500);
    }

    #[test]
    fn valid_frames_do_not_reopen_the_budget_for_forgers() {
        let mut f = Fixture::new(false);
        let forgers = forgers(&mut f);
        for i in 0..500u32 {
            let at = u64::from(i) * 20;
            for (n, id) in (0u32..).zip(&forgers) {
                f.pkt(*id, 10 + n, i * 960, at, sealed(i as u8));
                f.pkt(*id, 10 + n, i * 960 + 480, at + 10, vec![0xBA, 1]);
            }
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
        }
        let m = f.manifest();
        let forged: usize = forgers
            .iter()
            .map(|id| f.calls(*id) - track(&m, *id).packets as usize)
            .sum();
        assert!(forged <= forgers.len() + 6 + 2 * 10, "{forged}");
        assert_eq!(track(&m, a()).packets, 500);
    }

    #[test]
    fn server_e2ee_requirement_forces_decrypt() {
        let mut f = Fixture::new(true);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 0, opus(0));
        assert_eq!(f.calls(a()), 1);
        let m = f.manifest();
        assert_eq!(track(&m, a()).packets, 0);
        assert_eq!(track(&m, a()).discarded_packets, 1);
    }

    #[test]
    fn late_or_duplicate_packet_is_discarded() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 960, 0, opus(0));
        f.pkt(a(), 1, 0, 20, opus(1));
        f.pkt(a(), 1, 960, 40, opus(2));
        let t = f.manifest();
        assert_eq!(track(&t, a()).packets, 1);
        assert_eq!(track(&t, a()).discarded_packets, 2);
    }

    #[test]
    fn display_name_and_role_come_from_roster() {
        let mut f = Fixture::new(false);
        let mut host = member(a(), false, false);
        host.display_name = Some("Awen".into());
        host.role = Role::Host;
        f.roster(0, vec![host]);
        let m = f.manifest();
        let t = track(&m, a());
        assert_eq!(t.display_name.as_deref(), Some("Awen"));
        assert_eq!(t.role, Role::Host);
        assert_eq!(
            t.presence,
            vec![Presence {
                from_ms: 0,
                to_ms: None
            }]
        );
    }

    #[test]
    fn unknown_sender_is_discarded_until_the_roster_lists_it() {
        let mut f = Fixture::new(false);
        f.pkt(b(), 1, 0, 0, opus(0));
        f.pkt(b(), 1, 960, 20, opus(1));
        let m = f.manifest();
        let t = track(&m, b());
        assert_eq!(t.display_name, None);
        assert_eq!(t.role, Role::Member);
        assert!(t.presence.is_empty());
        assert_eq!(t.packets, 0);
        assert_eq!(t.discarded_packets, 2);
        assert_eq!(t.first_decrypted_ms, None);
        f.roster(40, vec![member(b(), false, false)]);
        f.pkt(b(), 1, 1920, 40, opus(2));
        let (m, out) = f.finish(100);
        let t = track(&m, b());
        assert_eq!(t.packets, 1);
        assert_eq!(t.first_decrypted_ms, Some(40));
        assert_eq!(chunks(&out)[0].1, vec![opus(2)]);
    }

    #[test]
    fn e2ee_sender_before_the_roster_never_takes_the_plaintext_path() {
        let mut f = Fixture::new(false);
        for i in 0..100u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, sealed(i as u8));
        }
        assert!(f.out.is_empty());
        assert_eq!(f.calls(a()), 0);
        f.roster(
            2_000,
            vec![member(a(), true, false), member(b(), false, false)],
        );
        let mut fired_at = Vec::new();
        for i in 100..=650u32 {
            let at = u64::from(i) * 20;
            let before = f.out.len();
            f.pkt(a(), 1, i * 960, at, sealed(i as u8));
            f.pkt(b(), 2, i * 960, at, opus(i as u8));
            if !undecryptable(&f.out[before..]).is_empty() {
                fired_at.push(at);
            }
        }
        assert_eq!(fired_at, vec![12_000]);
        let (m, out) = f.finish(13_100);
        let ta = track(&m, a());
        assert_eq!(ta.status, TrackStatus::Undecryptable);
        assert_eq!(ta.packets, 0);
        assert_eq!(ta.discarded_packets, 651);
        assert_eq!(ta.first_decrypted_ms, None);
        assert!(ta.segments.is_empty());
        let tb = track(&m, b());
        assert_eq!(tb.packets, 551);
        assert_eq!(tb.first_decrypted_ms, Some(2_000));
        assert!(chunks(&out)
            .iter()
            .all(|(k, _)| k.contains(&b().to_string())));
    }

    #[test]
    fn cumulative_rtp_drift_is_bounded() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        let step = (20 + 999) * 48;
        for i in 0..100u32 {
            f.pkt(a(), 1, i * step, u64::from(i) * 20, opus(i as u8));
        }
        let (m, _) = f.finish(2_000);
        let t = track(&m, a());
        assert!(t.discarded_packets > 0);
        let end = t
            .segments
            .iter()
            .map(|s| s.start_ms + s.chunks.iter().map(|c| c.samples).sum::<u64>() / 48)
            .max()
            .expect("segments");
        assert!(end <= 1_980 + 1_000, "recorded end {end} ms");
    }

    #[test]
    fn rtp_timestamp_reset_starts_a_new_segment() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 480_000, 0, opus(0));
        f.pkt(a(), 1, 480_960, 20, opus(1));
        f.pkt(a(), 1, 0, 40, opus(2));
        f.pkt(a(), 1, 960, 60, opus(3));
        let (m, _) = f.finish(100);
        let t = track(&m, a());
        assert_eq!(t.packets, 4);
        assert_eq!(t.discarded_packets, 0);
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[1].start_ms, 40);
    }

    #[test]
    fn segment_flood_is_capped_per_track() {
        let mut f = Fixture::new(false);
        f.roster(
            0,
            vec![member(a(), false, false), member(b(), false, false)],
        );
        for i in 0..200u32 {
            let at = u64::from(i) * 20;
            f.pkt(a(), 1, i.wrapping_mul(10_000_000), at, opus(i as u8));
            f.pkt(b(), 2, i * 960, at, opus(i as u8));
        }
        f.pkt(a(), 1, 7, 61_000, opus(0));
        let (m, out) = f.finish(62_000);
        let flooded = track(&m, a());
        assert_eq!(flooded.segments.len(), SEGMENT_CAP + 1);
        assert_eq!(flooded.packets, 201);
        assert_eq!(flooded.discarded_packets, 0);
        let puts = chunks(&out)
            .iter()
            .filter(|(k, _)| k.contains(&a().to_string()))
            .count();
        assert!(puts <= SEGMENT_CAP + 1, "{puts} chunks");
        let end = flooded
            .segments
            .iter()
            .map(|s| s.start_ms + s.chunks.iter().map(|c| c.samples).sum::<u64>() / 48)
            .max()
            .expect("segments");
        assert!(end <= 62_000, "recorded end {end} ms");
        let honest = track(&m, b());
        assert_eq!(honest.segments.len(), 1);
        assert_eq!(honest.packets, 200);
        assert_eq!(honest.discarded_packets, 0);
        let audio: Vec<Vec<u8>> = chunks(&out)
            .into_iter()
            .filter(|(k, _)| k.contains(&b().to_string()))
            .flat_map(|(_, packets)| packets)
            .collect();
        assert_eq!(audio, (0..200u8).map(opus).collect::<Vec<_>>());
    }

    fn arrivals(cycles: u32, lossy: u32) -> Vec<(u32, u64)> {
        let mut out = Vec::new();
        let mut last = 0;
        let mut n = 0u32;
        let mut arrive = |n: u32, release: u64, out: &mut Vec<(u32, u64)>| {
            last = if out.is_empty() {
                release
            } else {
                release.max(last + 1)
            };
            out.push((n, last));
        };
        for _ in 0..cycles {
            let stall = u64::from(n + 50) * 20 + 1_500;
            for k in 0..125 {
                let release = if k < 50 { u64::from(n) * 20 } else { stall };
                arrive(n, release, &mut out);
                n += 1;
            }
        }
        for i in 0..lossy {
            if i % 10 != 9 {
                arrive(n, u64::from(n) * 20, &mut out);
            }
            n += 1;
        }
        out
    }

    fn feed(f: &mut Fixture, from: ParticipantId, arrivals: &[(u32, u64)]) {
        for &(n, at) in arrivals {
            f.pkt(from, 1, n * 960, at, opus(n as u8));
        }
    }

    fn timeline(m: &Manifest, out: &[IngestOutput], who: ParticipantId) -> Vec<(u64, Vec<u8>)> {
        let all: HashMap<String, Vec<Vec<u8>>> = chunks(out).into_iter().collect();
        let mut segments = track(m, who).segments.clone();
        segments.sort_by_key(|s| (s.start_ms, s.index));
        let mut cursor = 0;
        let mut placed = Vec::new();
        for segment in &segments {
            cursor = u64::max(cursor, segment.start_ms / 20 * 20);
            for chunk in &segment.chunks {
                for packet in &all[chunk.key.as_str()] {
                    if packet.as_slice() != SILENCE_FRAME {
                        placed.push((cursor, packet.clone()));
                    }
                    cursor += 20;
                }
            }
        }
        placed
    }

    fn assert_placed(placed: &[(u64, Vec<u8>)], arrivals: &[(u32, u64)]) {
        assert_eq!(placed.len(), arrivals.len());
        for ((at, packet), &(n, _)) in placed.iter().zip(arrivals) {
            assert_eq!(packet, &opus(n as u8), "packet {n}");
            let expected = u64::from(n) * 20;
            assert!(
                at.abs_diff(expected) <= 60,
                "packet {n} at {at} ms, sent at {expected} ms"
            );
        }
    }

    #[test]
    fn bursty_link_keeps_all_audio_past_the_segment_cap() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        let arrivals = arrivals(15, 0);
        let wall = arrivals.last().expect("arrivals").1;
        assert!(wall < 60_000, "{wall}");
        feed(&mut f, a(), &arrivals);
        let (m, out) = f.finish(wall + 100);
        let t = track(&m, a());
        assert!(t.segments.len() <= SEGMENT_CAP);
        assert_eq!(t.packets, arrivals.len() as u64);
        assert_eq!(t.discarded_packets, 0);
        assert_placed(&timeline(&m, &out, a()), &arrivals);
    }

    #[test]
    fn loss_after_a_burst_stays_silence() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        let arrivals = arrivals(12, 500);
        feed(&mut f, a(), &arrivals);
        let wall = arrivals.last().expect("arrivals").1;
        let (m, out) = f.finish(wall + 100);
        let t = track(&m, a());
        assert_eq!(t.packets, arrivals.len() as u64);
        assert_eq!(t.discarded_packets, 0);
        assert_placed(&timeline(&m, &out, a()), &arrivals);
    }

    fn track_end(t: &Track) -> u64 {
        t.segments
            .iter()
            .map(|s| s.start_ms + s.chunks.iter().map(|c| c.samples).sum::<u64>() / 48)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn faster_than_real_time_sender_never_runs_ahead_of_wall_time() {
        let mut f = Fixture::new(false);
        f.roster(
            0,
            vec![member(a(), false, false), member(b(), false, false)],
        );
        for i in 0..3000u32 {
            f.pkt(a(), 1, i * 960, u64::from(i / 10), opus(i as u8));
        }
        for i in 0..100u32 {
            f.pkt(b(), 2, i * 960, 300 + u64::from(i) * 20, opus(i as u8));
        }
        let (m, _) = f.finish(2_300);
        let flooded = track(&m, a());
        assert!(track_end(flooded) <= 300 + 1_000, "{}", track_end(flooded));
        assert!(flooded.discarded_packets > 0);
        let honest = track(&m, b());
        assert_eq!(honest.packets, 100);
        assert_eq!(honest.segments.len(), 1);
        assert_eq!(honest.segments[0].start_ms, 300);
        assert_eq!(track_end(honest), 2_300);
        assert_eq!(m.duration_ms, 2_300);
    }

    #[test]
    fn long_packets_on_a_short_rtp_clock_stay_behind_wall_time() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        for i in 0..200u32 {
            f.pkt(
                a(),
                1,
                i * 960,
                u64::from(i) * 20,
                vec![0x1B, 0x02, i as u8],
            );
        }
        let (m, _) = f.finish(4_000);
        let t = track(&m, a());
        assert!(track_end(t) <= 3_980 + 1_000, "{}", track_end(t));
        assert!(t.discarded_packets > 0);
    }

    fn big(i: u32) -> Vec<u8> {
        let mut payload = vec![0x80; 1400];
        payload[1] = i as u8;
        payload
    }

    #[test]
    fn oversized_packet_is_discarded() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 0, opus(0));
        f.pkt(a(), 1, 960, 20, vec![0x78; 1501]);
        f.pkt(a(), 1, 1920, 40, opus(2));
        let (m, out) = f.finish(100);
        let t = track(&m, a());
        assert_eq!((t.packets, t.discarded_packets), (2, 1));
        assert_eq!(t.status, TrackStatus::Ok);
        let s = SILENCE_FRAME.to_vec();
        assert_eq!(chunks(&out)[0].1, vec![opus(0), s, opus(2)]);
    }

    #[test]
    fn track_over_its_byte_rate_is_dropped_and_the_others_continue() {
        let mut f = Fixture::new(false);
        f.roster(
            0,
            vec![member(a(), false, false), member(b(), false, false)],
        );
        for i in 0..1000u32 {
            let at = u64::from(i) * 5 / 2;
            f.pkt(a(), 1, i * 120, at, big(i));
            if i % 8 == 0 {
                f.pkt(b(), 2, i / 8 * 960, at, opus((i / 8) as u8));
            }
        }
        assert_eq!(dropped(&f.out), vec![a()]);
        let kept = track(&f.manifest(), a()).packets;
        let budget = TRACK_BYTE_BURST + TRACK_BYTES_PER_SEC * 5 / 2;
        assert!(kept * 1400 <= budget, "{kept} packets");
        assert!(kept >= TRACK_BYTE_BURST / 1400, "{kept} packets");
        f.roster(
            2_500,
            vec![member(a(), false, false), member(b(), false, false)],
        );
        f.pkt(a(), 1, 1000 * 120, 2_500, opus(0));
        let (m, out) = f.finish(2_600);
        assert_eq!(dropped(&out), vec![a()]);
        let abusive = track(&m, a());
        assert_eq!(abusive.status, TrackStatus::Dropped);
        assert_eq!(abusive.packets, kept);
        assert_eq!(abusive.discarded_packets, 1001 - kept);
        let stored: usize = chunks(&out)
            .iter()
            .filter(|(k, _)| k.contains(&a().to_string()))
            .map(|(_, packets)| packets.len())
            .sum();
        assert_eq!(stored as u64, kept);
        let honest = track(&m, b());
        assert_eq!(honest.status, TrackStatus::Ok);
        assert_eq!((honest.packets, honest.discarded_packets), (125, 0));
    }

    #[test]
    fn chunk_closes_on_size_before_60_seconds_of_audio() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        for i in 0..800u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, vec![0x78; 1400]);
        }
        let closed: Vec<&IngestOutput> = f.out.iter().collect();
        let [IngestOutput::Chunk { key, bytes, .. }] = closed.as_slice() else {
            panic!("expected one closed chunk, got {}", closed.len());
        };
        assert!(bytes.len() >= CHUNK_MAX_BYTES, "{}", bytes.len());
        assert!(bytes.len() < CHUNK_MAX_BYTES + 64 * 1024, "{}", bytes.len());
        let m = f.manifest();
        let listed = &track(&m, a()).segments[0].chunks;
        assert_eq!(listed.len(), 1);
        assert_eq!(&listed[0].key, key);
        assert!(listed[0].samples < CHUNK_SAMPLES);
        assert_eq!(track(&m, a()).discarded_packets, 0);
    }

    #[test]
    fn tracks_are_capped() {
        let mut f = Fixture::new(false);
        let everyone: Vec<_> = (1..=MAX_TRACKS as u128 + 3)
            .map(|n| member(pid(n), false, false))
            .collect();
        f.roster(0, everyone.clone());
        let left_out = pid(MAX_TRACKS as u128 + 1);
        f.pkt(left_out, 1, 0, 20, opus(0));
        f.pkt(pid(1), 2, 0, 20, opus(0));
        f.roster(250, everyone);
        let (m, out) = f.finish(500);
        assert_eq!(m.tracks.len(), MAX_TRACKS);
        assert!(m.tracks_capped);
        assert!(m.tracks.iter().all(|t| t.participant_id != left_out));
        assert_eq!(track(&m, pid(1)).packets, 1);
        assert_eq!(chunks(&out).len(), 1);
        assert!(!Fixture::new(false).manifest().tracks_capped);
    }

    #[test]
    fn track_shed_by_storage_is_dropped_at_the_next_roster() {
        let mut f = Fixture::new(false);
        let both = || vec![member(a(), false, false), member(b(), false, false)];
        f.roster(0, both());
        for i in 0..10u32 {
            f.pkt(a(), 1, i * 960, u64::from(i) * 20, opus(i as u8));
            f.pkt(b(), 2, i * 960, u64::from(i) * 20, opus(i as u8));
        }
        f.ingest.meta.shed.insert(a());
        f.roster(250, both());
        assert_eq!(dropped(&f.out), vec![a()]);
        f.roster(500, both());
        for i in 10..20u32 {
            f.pkt(a(), 1, i * 960, 500 + u64::from(i) * 20, opus(i as u8));
            f.pkt(b(), 2, i * 960, 500 + u64::from(i) * 20, opus(i as u8));
        }
        let (m, out) = f.finish(1_000);
        assert_eq!(dropped(&out), vec![a()]);
        let shed = track(&m, a());
        assert_eq!(shed.status, TrackStatus::Dropped);
        assert_eq!((shed.packets, shed.discarded_packets), (10, 10));
        let kept = track(&m, b());
        assert_eq!(kept.status, TrackStatus::Ok);
        assert_eq!(kept.packets, 20);
    }

    #[test]
    fn finish_never_shrinks_the_duration() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        f.pkt(a(), 1, 0, 3_000, opus(0));
        let (m, _) = f.finish(2_000);
        assert_eq!(m.duration_ms, 3_000);
    }

    #[test]
    fn manifest_snapshot_reads_dropped_packets() {
        let mut f = Fixture::new(false);
        f.roster(
            0,
            vec![member(a(), false, false), member(b(), false, false)],
        );
        for _ in 0..3 {
            f.ingest.meta.drops.record(a());
        }
        let m = f.manifest();
        assert_eq!(m.dropped_packets, 3);
        assert_eq!(m.status, ManifestStatus::Recording);
        assert_eq!(track(&m, a()).lost_ms, 60);
        assert_eq!(track(&m, b()).lost_ms, 0);
    }

    #[test]
    fn finish_closes_presence_and_sets_the_end() {
        let mut f = Fixture::new(false);
        f.roster(0, vec![member(a(), false, false)]);
        let (m, _) = f.finish(2_500);
        assert_eq!(track(&m, a()).presence[0].to_ms, Some(2_500));
        assert_eq!(m.duration_ms, 2_500);
        assert_eq!(m.ended_at.as_deref(), Some("1970-01-01T00:00:02.500Z"));
    }

    fn manifests(out: &[IngestOutput]) -> Vec<Manifest> {
        out.iter()
            .filter_map(|o| match o {
                IngestOutput::Manifest(manifest) => {
                    Some(serde_json::from_slice(manifest).expect("manifest"))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn idle_recording_rewrites_its_manifest_every_heartbeat() {
        let mut f = Fixture::new(false);
        for t in (0..=120_000u64).step_by(250) {
            f.roster(t, vec![member(a(), false, true)]);
        }
        let written: Vec<u64> = manifests(&f.out).iter().map(|m| m.duration_ms).collect();
        assert_eq!(written, [30_000, 60_000, 90_000, 120_000]);
    }

    #[test]
    fn mute_churn_keeps_the_manifest_bounded() {
        let mut f = Fixture::new(false);
        let hours = 3 * 3_600_000;
        for t in (0..hours).step_by(500) {
            let muted = (t / 500) % 2 == 1;
            f.roster(t, vec![member(a(), false, muted)]);
        }
        let m = f.manifest();
        let of_a = m.events.iter().filter(|e| e.participant_id == a()).count();
        assert!(of_a <= EVENTS_PER_TRACK, "{of_a}");
        assert!(f.ingest.manifest_json().len() < 64 * 1024);
    }

    #[test]
    fn rejoin_churn_keeps_presence_bounded() {
        let mut f = Fixture::new(false);
        for i in 0..10_000u64 {
            f.roster(i * 1_000, vec![member(a(), false, false)]);
            f.roster(i * 1_000 + 500, vec![]);
        }
        f.roster(10_000_000, vec![member(a(), false, false)]);
        let m = f.manifest();
        let presence = &track(&m, a()).presence;
        assert!(presence.len() <= PRESENCE_PER_TRACK);
        assert_eq!(presence[0].from_ms, 0);
        assert_eq!(presence.last().map(|p| p.to_ms), Some(None));
    }

    #[test]
    fn manifest_is_uploaded_at_most_once_per_interval() {
        let mut f = Fixture::new(false);
        let everyone: Vec<_> = (1..=20).map(|n| member(pid(n), false, false)).collect();
        f.roster(0, everyone.clone());
        let mut sent = 0;
        for t in (0..150_000u64).step_by(250) {
            if sent < 20 && t == sent * 3_000 {
                sent += 1;
                f.pkt(pid(u128::from(sent)), 1, 0, t, opus(0));
            }
            f.roster(t, everyone.clone());
        }
        assert_eq!(chunks(&f.out).len(), 20);
        let uploads = manifests(&f.out);
        let interval = millis(MANIFEST_EVERY);
        assert!(
            uploads.len() as u64 <= 150_000 / interval + 1,
            "{}",
            uploads.len()
        );
        let last = uploads.last().expect("manifest");
        let listed: usize = last
            .tracks
            .iter()
            .flat_map(|t| &t.segments)
            .map(|s| s.chunks.len())
            .sum();
        assert_eq!(listed, 20);
    }
}
