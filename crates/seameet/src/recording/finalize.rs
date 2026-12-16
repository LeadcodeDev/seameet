//! Remux of recorded chunks into one Ogg/Opus file per participant.
//!
//! Placement, silence and padding assume 20 ms (960-sample) Opus frames, so
//! every track ends exactly on the shared total.

use std::collections::HashSet;
use std::io;
use std::mem::take;
use std::ops::Range;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::{info, warn};
use uuid::Uuid;

use super::ingest::MANIFEST_HEARTBEAT;
use super::key::{manifest_key, parse_chunk_key, parts_prefix, track_key, ObjectKey};
use super::manifest::{
    rfc3339_millis, Chunk, Lease, Manifest, ManifestStatus, Segment, Track, TrackStatus,
};
use super::opus::{
    packet_samples, read_audio_packets, stream_serial, OggOpusWriter, FRAME_SAMPLES, SAMPLES_PER_MS,
};
use super::sink::{
    get_with_retry, put_with_retry, redact, RecordingSink, SinkError, SinkWriter,
    SHORT_RETRY_BUDGET,
};
use crate::domain::{ParticipantId, Role};

const MANIFEST_SUFFIX: &str = "/manifest.json";
const WRITE_BATCH: usize = 64 * 1024;

/// Failure while finalising a recording.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FinalizeError {
    /// Storage failure.
    #[error(transparent)]
    Sink(#[from] SinkError),
    /// The stored manifest could not be parsed.
    #[error("manifest is not valid JSON: {0}")]
    Manifest(#[from] serde_json::Error),
    /// The key does not point at a manifest.
    #[error("{0} is not a recording manifest key")]
    NotAManifest(String),
    /// Another live process holds the lease on the recording.
    #[error("recording {0} is leased by another process")]
    Leased(ObjectKey),
    /// A chunk the manifest lists is gone from storage.
    #[error("recording chunk {0} is missing")]
    MissingChunk(ObjectKey),
}

fn frame_floor(ms: u64) -> u64 {
    ms.saturating_mul(SAMPLES_PER_MS) / FRAME_SAMPLES * FRAME_SAMPLES
}

fn gap_frames(cursor: u64, target: u64) -> u64 {
    target.saturating_sub(cursor) / FRAME_SAMPLES
}

fn track_end(track: &Track) -> u64 {
    track.segments.iter().fold(0, |cursor, segment| {
        let start = cursor + gap_frames(cursor, frame_floor(segment.start_ms)) * FRAME_SAMPLES;
        start
            + segment
                .chunks
                .iter()
                .map(|chunk| chunk.samples)
                .sum::<u64>()
    })
}

impl FinalizeError {
    pub(crate) fn redacted(&self) -> &'static str {
        match self {
            FinalizeError::Sink(error) => redact(error),
            FinalizeError::Manifest(_) => "invalid manifest",
            FinalizeError::NotAManifest(_) => "not a manifest key",
            FinalizeError::Leased(_) => "leased by another process",
            FinalizeError::MissingChunk(_) => "chunk missing",
        }
    }
}

fn io_error(error: io::Error) -> SinkError {
    SinkError::Backend(Box::new(error))
}

async fn write_batches<W: SinkWriter>(
    writer: &mut W,
    pending: &mut BytesMut,
    min: usize,
) -> Result<(), SinkError> {
    while !pending.is_empty() && pending.len() >= min {
        let len = pending.len().min(WRITE_BATCH);
        writer.write(pending.split_to(len).freeze()).await?;
    }
    Ok(())
}

struct Output<'w, W> {
    writer: &'w mut W,
    ogg: OggOpusWriter,
    pending: BytesMut,
    total: u64,
    cut: u64,
}

impl<'w, W: SinkWriter> Output<'w, W> {
    fn new(writer: &'w mut W, ogg: OggOpusWriter, total: u64) -> Self {
        Self {
            writer,
            ogg,
            pending: BytesMut::new(),
            total,
            cut: 0,
        }
    }

    async fn flush(&mut self) -> Result<(), SinkError> {
        self.pending.extend_from_slice(&self.ogg.take_bytes());
        write_batches(self.writer, &mut self.pending, WRITE_BATCH).await
    }

    async fn push(&mut self, packet: &[u8], samples: u32) -> Result<(), SinkError> {
        if self.ogg.granule() + u64::from(samples) > self.total {
            self.cut += u64::from(samples);
            return Ok(());
        }
        self.ogg.push(packet, samples).map_err(io_error)?;
        self.flush().await
    }

    async fn silence(&mut self, frames: u64) -> Result<(), SinkError> {
        let room = self.total.saturating_sub(self.ogg.granule()) / FRAME_SAMPLES;
        for _ in 0..frames.min(room) {
            self.ogg.push_silence(1).map_err(io_error)?;
            self.flush().await?;
        }
        Ok(())
    }

    async fn finish(self) -> Result<(), SinkError> {
        let Self {
            writer,
            ogg,
            mut pending,
            ..
        } = self;
        pending.extend_from_slice(&ogg.finish().map_err(io_error)?);
        write_batches(writer, &mut pending, 1).await
    }
}

async fn load<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
) -> Result<Option<Vec<Vec<u8>>>, FinalizeError> {
    let bytes = match get_with_retry(sink, key, SHORT_RETRY_BUDGET).await {
        Ok(bytes) => bytes,
        Err(SinkError::NotFound(_)) => return Err(FinalizeError::MissingChunk(key.clone())),
        Err(error) => return Err(error.into()),
    };
    match read_audio_packets(bytes) {
        Ok(packets) => Ok(Some(packets)),
        Err(error) => {
            warn!(%key, %error, "recording chunk is unreadable, filled with silence");
            Ok(None)
        }
    }
}

async fn place<W: SinkWriter>(
    out: &mut Output<'_, W>,
    track: &Track,
    segment: &Segment,
) -> Result<(), SinkError> {
    let cursor = out.ogg.granule();
    let target = frame_floor(segment.start_ms);
    if target < cursor {
        warn!(
            participant = %track.participant_id,
            segment = segment.index,
            overlap_ms = (cursor - target) / SAMPLES_PER_MS,
            "recording segment overlaps the previous one, appended after it"
        );
    }
    out.silence(gap_frames(cursor, target)).await
}

async fn write_track<S: RecordingSink>(
    sink: &S,
    writer: &mut S::Writer,
    track: &Track,
    total: u64,
) -> Result<u64, FinalizeError> {
    let mut out = Output::new(
        writer,
        OggOpusWriter::new(stream_serial(track.participant_id)),
        total,
    );
    let mut lost_ms = 0;
    for segment in &track.segments {
        place(&mut out, track, segment).await?;
        for chunk in &segment.chunks {
            match load(sink, &chunk.key).await? {
                Some(packets) => {
                    for packet in &packets {
                        if let Some(samples) = packet_samples(packet) {
                            out.push(packet, samples).await?;
                        }
                    }
                }
                None => {
                    out.silence(chunk.samples / FRAME_SAMPLES).await?;
                    lost_ms += chunk.samples / SAMPLES_PER_MS;
                }
            }
        }
    }
    let cursor = out.ogg.granule();
    out.silence(gap_frames(cursor, total)).await?;
    if out.ogg.granule() != total {
        warn!(
            participant = %track.participant_id,
            granule = out.ogg.granule(),
            total,
            "recording track does not end on the shared total"
        );
    }
    lost_ms += out.cut / SAMPLES_PER_MS;
    out.finish().await?;
    Ok(lost_ms)
}

async fn remux<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
    track: &Track,
    total: u64,
) -> Result<u64, FinalizeError> {
    let mut writer = sink.create(key).await?;
    match write_track(sink, &mut writer, track, total).await {
        Ok(lost_ms) => {
            writer.finish().await?;
            Ok(lost_ms)
        }
        Err(error) => {
            if let Err(abort) = writer.abort().await {
                warn!(%key, error = %abort, "recording file could not be aborted");
            }
            Err(error)
        }
    }
}

pub(crate) async fn finalize<S: RecordingSink>(
    sink: &S,
    instance: Uuid,
    mut manifest: Manifest,
    interrupted: bool,
) -> Result<Manifest, FinalizeError> {
    let id = manifest.recording_id;
    let key = manifest_key(id);
    if let Ok(stored) = get_with_retry(sink, &key, SHORT_RETRY_BUDGET).await {
        let held = serde_json::from_slice::<Manifest>(&stored)
            .ok()
            .and_then(|stored| stored.lease)
            .is_some_and(|lease| lease.blocks(instance, SystemTime::now()));
        if held {
            return Err(FinalizeError::Leased(key));
        }
    }
    let mut leased = manifest.clone();
    leased.lease = Some(Lease::new(instance, SystemTime::now()));
    store(sink, &leased).await?;
    let result = {
        let work = remux_tracks(sink, &mut manifest, interrupted);
        tokio::pin!(work);
        let mut renewals = interval_at(Instant::now() + MANIFEST_HEARTBEAT, MANIFEST_HEARTBEAT);
        renewals.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                result = &mut work => break result,
                _ = renewals.tick() => {
                    leased.lease = Some(Lease::new(instance, SystemTime::now()));
                    if let Err(error) = store(sink, &leased).await {
                        warn!(%id, %error, "recording lease could not be renewed");
                    }
                }
            }
        }
    };
    if let Err(error) = result {
        leased.lease = None;
        if let Err(release) = store(sink, &leased).await {
            warn!(%id, error = %release, "recording lease could not be released");
        }
        return Err(error);
    }
    store(sink, &manifest).await?;
    Ok(release_parts(sink, manifest).await)
}

async fn remux_tracks<S: RecordingSink>(
    sink: &S,
    manifest: &mut Manifest,
    interrupted: bool,
) -> Result<(), FinalizeError> {
    for track in &mut manifest.tracks {
        track
            .segments
            .sort_by_key(|segment| (segment.start_ms, segment.index));
    }
    let wall = frame_floor(manifest.duration_ms);
    let total = manifest
        .tracks
        .iter()
        .map(track_end)
        .max()
        .unwrap_or(0)
        .clamp(wall, wall.saturating_add(FRAME_SAMPLES));
    let id = manifest.recording_id;
    for track in &mut manifest.tracks {
        if track.segments.iter().any(|s| !s.chunks.is_empty()) {
            let key = track_key(id, track.participant_id);
            track.lost_ms += remux(sink, &key, track, total).await?;
            track.file = Some(key);
        }
        track.duration_ms = total / SAMPLES_PER_MS;
        for presence in &mut track.presence {
            presence.to_ms.get_or_insert(track.duration_ms);
        }
    }
    manifest.status = ManifestStatus::Complete;
    manifest.interrupted = interrupted;
    manifest.lease = None;
    manifest.duration_ms = total / SAMPLES_PER_MS;
    if interrupted && manifest.ended_at.is_none() {
        manifest.ended_at = parse_rfc3339_millis(&manifest.started_at)
            .map(|start| rfc3339_millis(start + Duration::from_millis(manifest.duration_ms)));
    }
    Ok(())
}

async fn store<S: RecordingSink>(sink: &S, manifest: &Manifest) -> Result<(), FinalizeError> {
    let json = serde_json::to_vec(manifest)?;
    let key = manifest_key(manifest.recording_id);
    put_with_retry(sink, &key, Bytes::from(json), SHORT_RETRY_BUDGET).await?;
    Ok(())
}

/// Deletes the parts a complete manifest still lists, then stores it without
/// them. Only listed parts are deleted: they are the ones the final files
/// were built from.
async fn release_parts<S: RecordingSink>(sink: &S, mut manifest: Manifest) -> Manifest {
    let id = manifest.recording_id;
    if manifest.tracks.iter().all(|t| t.segments.is_empty()) {
        return manifest;
    }
    let listed = manifest
        .tracks
        .iter()
        .flat_map(|t| &t.segments)
        .flat_map(|s| &s.chunks);
    for chunk in listed {
        if let Err(error) = sink.delete(&chunk.key).await {
            warn!(key = %chunk.key, %error, "recording part could not be deleted");
            return manifest;
        }
    }
    let parts: Vec<Vec<Segment>> = manifest
        .tracks
        .iter_mut()
        .map(|t| take(&mut t.segments))
        .collect();
    if let Err(error) = store(sink, &manifest).await {
        warn!(%id, %error, "recording manifest still lists its deleted parts");
        for (track, segments) in manifest.tracks.iter_mut().zip(parts) {
            track.segments = segments;
        }
    }
    manifest
}

fn recovered_track(participant_id: ParticipantId) -> Track {
    Track {
        participant_id,
        display_name: None,
        role: Role::Member,
        status: TrackStatus::Ok,
        e2ee: false,
        file: None,
        duration_ms: 0,
        first_decrypted_ms: None,
        presence: Vec::new(),
        packets: 0,
        discarded_packets: 0,
        lost_ms: 0,
        undecryptable: Vec::new(),
        segments: Vec::new(),
    }
}

async fn chunk_samples<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
) -> Result<Option<u64>, FinalizeError> {
    let packets = load(sink, key).await?;
    Ok(packets.map(|packets| {
        packets
            .iter()
            .filter_map(|packet| packet_samples(packet))
            .map(u64::from)
            .sum()
    }))
}

/// Adds the chunks stored under `parts/` that the manifest does not list. The
/// manifest is written every few seconds at most, so an interrupted recorder
/// has usually uploaded chunks after its last write. A segment the manifest
/// does not know starts at its last known offset, the earliest it can be.
async fn adopt_unlisted_chunks<S: RecordingSink>(
    sink: &S,
    manifest: &mut Manifest,
) -> Result<(), FinalizeError> {
    let parts = parts_prefix(manifest.recording_id);
    let listed: HashSet<ObjectKey> = manifest
        .tracks
        .iter()
        .flat_map(|t| &t.segments)
        .flat_map(|s| &s.chunks)
        .map(|c| c.key.clone())
        .collect();
    let mut unlisted: Vec<_> = sink
        .list(&parts)
        .await?
        .into_iter()
        .filter(|key| !listed.contains(key))
        .filter_map(|key| {
            let (pid, segment, chunk) = parse_chunk_key(&parts, &key)?;
            Some((*pid.as_uuid(), segment, chunk, key))
        })
        .collect();
    unlisted.sort();
    let unplaced_ms = manifest.duration_ms;
    let mut adopted = 0u32;
    let mut end = 0;
    for (pid, index, _, key) in unlisted {
        let Some(samples) = chunk_samples(sink, &key).await? else {
            warn!(%key, "recording chunk missing from the manifest left out");
            continue;
        };
        let pid = ParticipantId::new(pid);
        let track = match manifest.tracks.iter_mut().find(|t| t.participant_id == pid) {
            Some(track) => track,
            None => {
                manifest.tracks.push(recovered_track(pid));
                match manifest.tracks.last_mut() {
                    Some(track) => track,
                    None => continue,
                }
            }
        };
        if !track.segments.iter().any(|s| s.index == index) {
            track.segments.push(Segment {
                index,
                start_ms: unplaced_ms,
                chunks: Vec::new(),
            });
        }
        if let Some(segment) = track.segments.iter_mut().find(|s| s.index == index) {
            segment.chunks.push(Chunk { key, samples });
        }
        track
            .segments
            .sort_by_key(|segment| (segment.start_ms, segment.index));
        end = end.max(track_end(track));
        adopted += 1;
    }
    if adopted > 0 {
        manifest.duration_ms = manifest.duration_ms.max(end.div_ceil(SAMPLES_PER_MS));
        info!(
            id = %manifest.recording_id,
            adopted,
            "recording chunks missing from the manifest were recovered"
        );
    }
    Ok(())
}

pub(crate) fn parse_rfc3339_millis(s: &str) -> Option<SystemTime> {
    let bytes = s.as_bytes();
    let layout = bytes.len() == 24
        && [
            (4, b'-'),
            (7, b'-'),
            (10, b'T'),
            (13, b':'),
            (16, b':'),
            (19, b'.'),
            (23, b'Z'),
        ]
        .iter()
        .all(|&(at, sep)| bytes[at] == sep);
    if !layout {
        return None;
    }
    let num = |range: Range<usize>| -> Option<i64> {
        let digits = s.get(range)?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second, milli) = (num(11..13)?, num(14..16)?, num(17..19)?, num(20..23)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1_000 + milli;
    Some(UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).ok()?))
}

pub(crate) async fn finalize_from_key<S: RecordingSink>(
    sink: &S,
    instance: Uuid,
    key: &ObjectKey,
) -> Result<Manifest, FinalizeError> {
    if !key.as_str().ends_with(MANIFEST_SUFFIX) {
        return Err(FinalizeError::NotAManifest(key.to_string()));
    }
    let stored = get_with_retry(sink, key, SHORT_RETRY_BUDGET).await?;
    let mut manifest: Manifest = serde_json::from_slice(&stored)?;
    if manifest_key(manifest.recording_id) != *key {
        return Err(FinalizeError::NotAManifest(key.to_string()));
    }
    match manifest.status {
        ManifestStatus::Complete => Ok(release_parts(sink, manifest).await),
        ManifestStatus::Recording => {
            adopt_unlisted_chunks(sink, &mut manifest).await?;
            finalize(sink, instance, manifest, true).await
        }
        ManifestStatus::Failed => finalize(sink, instance, manifest, false).await,
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use bytes::Bytes;
    use serde_json::Value;
    use tokio::time::Instant;
    use uuid::Uuid;

    use super::*;
    use crate::apps::FrameError;
    use crate::domain::{ParticipantId, RecordingId, Role};
    use crate::recording::ingest::{Decrypt, Ingest, IngestOutput, RecordingMeta};
    use crate::recording::key::{chunk_key, manifest_key, track_key};
    use crate::recording::manifest::rfc3339_millis;
    use crate::recording::manifest::{
        Chunk, ManifestStatus, Presence, RecorderInfo, Segment, Track, TrackStatus,
    };
    use crate::recording::opus::{read_audio_packets, stream_serial, OggOpusWriter, SILENCE_FRAME};
    use crate::recording::sink::{RecordingSink, SinkWriter};
    use crate::recording::testing::{MemorySink, MemoryWriter};
    use crate::sfu::tap::{RosterSnapshot, TappedPacket};
    use crate::signaling::message::ParticipantStatus;

    struct Clear;

    impl Decrypt for Clear {
        fn decrypt(&mut self, _: ParticipantId, _: &[u8]) -> Result<Vec<u8>, FrameError> {
            Err(FrameError::NoKey)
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

    fn voice(n: usize) -> Vec<u8> {
        vec![0x78, (n % 251) as u8]
    }

    async fn store_chunk(
        sink: &MemorySink,
        rid: RecordingId,
        who: ParticipantId,
        segment: u32,
        index: u32,
        packets: &[Vec<u8>],
    ) -> Chunk {
        let mut w = OggOpusWriter::new(stream_serial(who));
        for p in packets {
            w.push(p, 960).unwrap();
        }
        let key = chunk_key(rid, who, segment, index);
        sink.put(&key, Bytes::from(w.finish().unwrap()))
            .await
            .unwrap();
        Chunk {
            key,
            samples: packets.len() as u64 * 960,
        }
    }

    fn voices(n: usize) -> Vec<Vec<u8>> {
        (0..n).map(voice).collect()
    }

    fn track(who: ParticipantId, segments: Vec<Segment>) -> Track {
        Track {
            participant_id: who,
            display_name: None,
            role: Role::Member,
            status: TrackStatus::Ok,
            e2ee: false,
            file: None,
            duration_ms: 0,
            first_decrypted_ms: Some(0),
            presence: vec![Presence {
                from_ms: 0,
                to_ms: None,
            }],
            packets: 0,
            discarded_packets: 0,
            lost_ms: 0,
            undecryptable: Vec::new(),
            segments,
        }
    }

    fn manifest(rid: RecordingId, duration_ms: u64, tracks: Vec<Track>) -> Manifest {
        Manifest {
            version: 1,
            recording_id: rid,
            room_id: "room".into(),
            status: ManifestStatus::Recording,
            started_at: "2025-12-01T12:00:00.000Z".into(),
            ended_at: None,
            duration_ms,
            stop_reason: None,
            interrupted: false,
            recorder: RecorderInfo {
                app_id: pid(0xaa),
                fingerprint: "12345".into(),
            },
            failure: None,
            dropped_packets: 0,
            tracks_capped: false,
            tracks,
            events: Vec::new(),
            lease: None,
        }
    }

    fn segment(index: u32, start_ms: u64, chunks: Vec<Chunk>) -> Segment {
        Segment {
            index,
            start_ms,
            chunks,
        }
    }

    fn pages(bytes: Bytes) -> Vec<ogg::Packet> {
        let mut reader = ogg::PacketReader::new(Cursor::new(bytes));
        let mut out = Vec::new();
        while let Some(p) = reader.read_packet().unwrap() {
            out.push(p);
        }
        out
    }

    fn file(sink: &MemorySink, rid: RecordingId, who: ParticipantId) -> Bytes {
        sink.object(track_key(rid, who).as_str()).expect("file")
    }

    fn last_granule(bytes: Bytes) -> u64 {
        pages(bytes).last().expect("packet").absgp_page()
    }

    fn found(m: &Manifest, who: ParticipantId) -> &Track {
        m.tracks
            .iter()
            .find(|t| t.participant_id == who)
            .expect("track")
    }

    async fn two_speakers(sink: &MemorySink, rid: RecordingId) -> Manifest {
        let ca = store_chunk(sink, rid, a(), 0, 0, &voices(100)).await;
        let cb = store_chunk(sink, rid, b(), 0, 0, &voices(50)).await;
        manifest(
            rid,
            3000,
            vec![
                track(a(), vec![segment(0, 0, vec![ca])]),
                track(b(), vec![segment(0, 1000, vec![cb])]),
            ],
        )
    }

    fn parts(sink: &MemorySink, rid: RecordingId) -> Vec<String> {
        let prefix = format!("{rid}/parts/");
        sink.keys()
            .into_iter()
            .filter(|k| k.starts_with(&prefix))
            .collect()
    }

    #[tokio::test]
    async fn short_frames_do_not_panic() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let mut w = OggOpusWriter::new(stream_serial(a()));
        w.push(&[0x60, 1], 480).unwrap();
        let key = chunk_key(rid, a(), 0, 0);
        sink.put(&key, Bytes::from(w.finish().unwrap()))
            .await
            .unwrap();
        let chunk = Chunk { key, samples: 480 };
        let m = manifest(rid, 30, vec![track(a(), vec![segment(0, 0, vec![chunk])])]);
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert!(sink.object(track_key(rid, a()).as_str()).is_some());
    }

    #[tokio::test]
    async fn tracks_start_at_zero_and_share_one_length() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let m = finalize(&sink, Uuid::nil(), two_speakers(&sink, rid).await, false)
            .await
            .unwrap();
        let audio_b = read_audio_packets(file(&sink, rid, b())).unwrap();
        assert!(audio_b[..50].iter().all(|p| p == &SILENCE_FRAME));
        assert_eq!(audio_b[50..100], voices(50)[..]);
        assert!(audio_b[100..].iter().all(|p| p == &SILENCE_FRAME));
        for who in [a(), b()] {
            assert_eq!(last_granule(file(&sink, rid, who)), 144_000);
            let t = found(&m, who);
            assert_eq!(t.duration_ms, 3000);
            assert_eq!(t.file, Some(track_key(rid, who)));
            assert_eq!(t.presence[0].to_ms, Some(3000));
        }
        assert_eq!(m.status, ManifestStatus::Complete);
        assert!(!m.interrupted);
    }

    #[tokio::test]
    async fn rejoin_segments_are_one_stream_with_one_serial() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let first = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let second = store_chunk(&sink, rid, a(), 1, 0, &voices(50)).await;
        let m = manifest(
            rid,
            3000,
            vec![track(
                a(),
                vec![segment(1, 2000, vec![second]), segment(0, 0, vec![first])],
            )],
        );
        finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        let bytes = file(&sink, rid, a());
        let packets = pages(bytes.clone());
        assert!(packets
            .iter()
            .all(|p| p.stream_serial() == stream_serial(a())));
        assert_eq!(packets.last().unwrap().absgp_page(), 144_000);
        let audio = read_audio_packets(bytes).unwrap();
        assert_eq!(audio.len(), 150);
        assert_eq!(audio[..50], voices(50)[..]);
        assert!(audio[50..100].iter().all(|p| p == &SILENCE_FRAME));
        assert_eq!(audio[100..], voices(50)[..]);
    }

    #[tokio::test]
    async fn overlapping_segment_is_appended_after_the_previous_one() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let first = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let second = store_chunk(&sink, rid, a(), 1, 0, &voices(50)).await;
        let ca = segment(0, 0, vec![first]);
        let cb = segment(1, 500, vec![second]);
        let m = manifest(
            rid,
            2000,
            vec![track(a(), vec![ca, cb]), track(b(), Vec::new())],
        );
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        let audio = read_audio_packets(file(&sink, rid, a())).unwrap();
        assert_eq!(audio.len(), 100);
        assert!(audio.iter().all(|p| p != &SILENCE_FRAME));
        assert_eq!(found(&m, a()).duration_ms, 2000);
        assert_eq!(found(&m, b()).duration_ms, 2000);
    }

    #[tokio::test]
    async fn a_track_without_audio_gets_no_file() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let chunk = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let m = manifest(
            rid,
            2000,
            vec![
                track(a(), vec![segment(0, 0, vec![chunk])]),
                track(b(), Vec::new()),
                track(pid(0x0c), vec![segment(0, 500, Vec::new())]),
            ],
        );
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(found(&m, a()).file, Some(track_key(rid, a())));
        for silent in [b(), pid(0x0c)] {
            let t = found(&m, silent);
            assert_eq!(t.file, None);
            assert_eq!(t.duration_ms, 2000);
            assert_eq!(t.presence[0].to_ms, Some(2000));
            assert!(sink.object(track_key(rid, silent).as_str()).is_none());
        }
    }

    #[tokio::test]
    async fn parts_are_deleted_after_the_manifest_is_complete() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        finalize(&sink, Uuid::nil(), two_speakers(&sink, rid).await, false)
            .await
            .unwrap();
        assert!(parts(&sink, rid).is_empty());
        let ops = sink.ops();
        let put = ops
            .iter()
            .position(|op| *op == format!("put {rid}/manifest.json"))
            .expect("put");
        let delete = ops
            .iter()
            .position(|op| op.starts_with(&format!("delete {rid}/parts/")))
            .expect("delete");
        assert!(put < delete);
        assert!(!ops.contains(&format!("delete {rid}/parts")));
        let json: Value =
            serde_json::from_slice(&sink.object(manifest_key(rid).as_str()).unwrap()).unwrap();
        assert_eq!(json["status"], "complete");
        for t in json["tracks"].as_array().unwrap() {
            assert!(t.get("segments").is_none());
        }
    }

    #[tokio::test]
    async fn a_missing_chunk_fails_finalisation_and_keeps_the_others() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let c0 = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let c1 = Chunk {
            key: chunk_key(rid, a(), 0, 1),
            samples: 48_000,
        };
        let c2 = store_chunk(&sink, rid, a(), 0, 2, &voices(50)).await;
        let kept = [c0.key.clone(), c2.key.clone()];
        let m = manifest(
            rid,
            3000,
            vec![track(a(), vec![segment(0, 0, vec![c0, c1.clone(), c2])])],
        );
        let result = finalize(&sink, Uuid::nil(), m, false).await;
        assert!(matches!(result, Err(FinalizeError::MissingChunk(k)) if k == c1.key));
        for key in &kept {
            assert!(sink.object(key.as_str()).is_some());
        }
        assert!(sink.object(track_key(rid, a()).as_str()).is_none());
        let stored: Manifest =
            serde_json::from_slice(&sink.object(manifest_key(rid).as_str()).unwrap()).unwrap();
        assert_eq!(stored.status, ManifestStatus::Recording);
        assert_eq!(stored.lease, None);
    }

    #[derive(Clone)]
    struct Slow {
        inner: MemorySink,
    }

    impl RecordingSink for Slow {
        type Writer = SlowWriter;

        async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
            self.inner.put(key, body).await
        }

        async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
            self.inner.get(key).await
        }

        async fn create(&self, key: &ObjectKey) -> Result<SlowWriter, SinkError> {
            Ok(SlowWriter(self.inner.create(key).await?))
        }

        async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
            self.inner.delete(key).await
        }
    }

    struct SlowWriter(MemoryWriter);

    impl SinkWriter for SlowWriter {
        async fn write(&mut self, chunk: Bytes) -> Result<(), SinkError> {
            tokio::time::sleep(Duration::from_secs(100)).await;
            self.0.write(chunk).await
        }

        async fn finish(self) -> Result<(), SinkError> {
            self.0.finish().await
        }

        async fn abort(self) -> Result<(), SinkError> {
            self.0.abort().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finalisation_renews_its_lease_while_it_runs() {
        let inner = MemorySink::default();
        let rid = RecordingId::random();
        let c0 = store_chunk(&inner, rid, a(), 0, 0, &voices(50)).await;
        let sink = Slow {
            inner: inner.clone(),
        };
        let m = manifest(rid, 1000, vec![track(a(), vec![segment(0, 0, vec![c0])])]);
        let instance = Uuid::from_u128(9);
        let m = finalize(&sink, instance, m, false).await.unwrap();
        assert_eq!(m.lease, None);
        let puts = inner
            .ops()
            .iter()
            .filter(|op| **op == format!("put {}", manifest_key(rid)))
            .count();
        assert!(puts >= 5, "{puts}");
        let stored: Manifest =
            serde_json::from_slice(&inner.object(manifest_key(rid).as_str()).unwrap()).unwrap();
        assert_eq!(stored.status, ManifestStatus::Complete);
        assert_eq!(stored.lease, None);
    }

    #[tokio::test]
    async fn finalisation_refuses_a_recording_leased_by_another_process() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let c0 = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let mut held = manifest(rid, 1000, vec![track(a(), vec![segment(0, 0, vec![c0])])]);
        held.lease = Some(Lease::new(Uuid::from_u128(7), SystemTime::now()));
        store(&sink, &held).await.unwrap();
        let before = sink.object(manifest_key(rid).as_str());
        let result = finalize(&sink, Uuid::from_u128(8), held.clone(), false).await;
        assert!(matches!(result, Err(FinalizeError::Leased(_))));
        assert_eq!(sink.object(manifest_key(rid).as_str()), before);
        assert!(finalize(&sink, Uuid::from_u128(7), held, false)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn unreadable_chunk_becomes_silence_and_lost_ms() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let key = chunk_key(rid, a(), 0, 0);
        sink.put(&key, Bytes::from_static(b"garbage"))
            .await
            .unwrap();
        let chunk = Chunk {
            key,
            samples: 48_000,
        };
        let m = manifest(
            rid,
            1000,
            vec![track(a(), vec![segment(0, 0, vec![chunk])])],
        );
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(found(&m, a()).lost_ms, 1000);
        assert_eq!(last_granule(file(&sink, rid, a())), 48_000);
    }

    struct Recorder {
        ingest: Ingest<Clear>,
        base: Instant,
        out: Vec<IngestOutput>,
    }

    impl Recorder {
        fn at(&self, ms: u64) -> Instant {
            self.base + Duration::from_millis(ms)
        }

        fn packet(&mut self, from: ParticipantId, ssrc: u32, i: u32) {
            let packet = TappedPacket {
                from,
                ssrc,
                rtp_ts: i * 960,
                received_at: self.at(u64::from(i) * 20),
                payload: Bytes::from(voice(i as usize)),
            };
            self.ingest.on_packet(packet, &mut self.out);
        }

        fn send(&mut self, from: ParticipantId, ssrc: u32, rtp_ts: u32, at_ms: u64, opus: Vec<u8>) {
            let packet = TappedPacket {
                from,
                ssrc,
                rtp_ts,
                received_at: self.at(at_ms),
                payload: Bytes::from(opus),
            };
            self.ingest.on_packet(packet, &mut self.out);
        }

        fn roster(&mut self, at_ms: u64) {
            let member = |id| ParticipantStatus {
                id,
                display_name: None,
                audio_muted: false,
                video_muted: false,
                screen_sharing: false,
                e2ee: false,
                role: Role::Member,
            };
            let roster = RosterSnapshot {
                at: self.at(at_ms),
                participants: vec![member(a()), member(b())],
            };
            self.ingest.on_roster(roster, &mut self.out);
        }
    }

    #[tokio::test]
    async fn finalize_recording_recovers_an_interrupted_manifest() {
        let rid = RecordingId::random();
        let base = Instant::now();
        let meta = RecordingMeta {
            id: rid,
            instance: Uuid::nil(),
            room_id: "room".into(),
            started: base,
            started_utc: SystemTime::UNIX_EPOCH,
            recorder: RecorderInfo {
                app_id: pid(0xaa),
                fingerprint: "12345".into(),
            },
            e2ee_required: false,
            drops: Arc::new(crate::sfu::tap::TapDrops::default()),
            shed: Arc::default(),
        };
        let mut rec = Recorder {
            ingest: Ingest::new(Clear, meta),
            base,
            out: Vec::new(),
        };
        rec.roster(0);
        for i in 0..3001 {
            rec.packet(a(), 1, i);
        }
        for i in 0..1500 {
            rec.packet(b(), 2, i);
        }
        rec.roster(60_100);
        let sink = MemorySink::default();
        let key = manifest_key(rid);
        let mut stored = 0;
        for output in rec.out {
            match output {
                IngestOutput::Chunk {
                    key: chunk, bytes, ..
                } => {
                    sink.put(&chunk, bytes).await.unwrap();
                    stored += 1;
                }
                IngestOutput::Manifest(manifest) => sink.put(&key, manifest).await.unwrap(),
                IngestOutput::Undecryptable { .. } | IngestOutput::Dropped { .. } => {}
            }
        }
        assert_eq!(stored, 2);
        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert!(m.interrupted);
        let (ta, tb) = (found(&m, a()), found(&m, b()));
        assert_eq!(ta.duration_ms, 60_100);
        assert_eq!(ta.duration_ms, tb.duration_ms);
        for who in [a(), b()] {
            assert_eq!(last_granule(file(&sink, rid, who)), 60_100 * 48);
        }
        assert!(parts(&sink, rid).is_empty());
        let stored: Manifest = serde_json::from_slice(&sink.object(key.as_str()).unwrap()).unwrap();
        assert_eq!(stored, m);
        assert_eq!(m.duration_ms, 60_100);
        assert_eq!(m.ended_at.as_deref(), Some("1970-01-01T00:01:00.100Z"));
    }

    #[tokio::test]
    async fn finalize_is_idempotent_on_complete() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let key = manifest_key(rid);
        let m = two_speakers(&sink, rid).await;
        sink.put(&key, Bytes::from(serde_json::to_vec(&m).unwrap()))
            .await
            .unwrap();
        let first = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        let writes = |ops: Vec<String>| {
            ops.into_iter()
                .filter(|op| op.starts_with("put ") || op.starts_with("create "))
                .count()
        };
        let before = writes(sink.ops());
        let second = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert_eq!(second, first);
        assert_eq!(writes(sink.ops()), before);
    }

    #[tokio::test]
    async fn finalize_from_key_rejects_other_keys() {
        let sink = MemorySink::default();
        let key = ObjectKey::new("r/parts/x.opus").unwrap();
        assert!(matches!(
            finalize_from_key(&sink, Uuid::nil(), &key).await,
            Err(FinalizeError::NotAManifest(k)) if k == "r/parts/x.opus"
        ));
    }

    #[tokio::test]
    async fn finalize_from_key_rejects_a_manifest_stored_under_another_id() {
        let sink = MemorySink::default();
        let victim = RecordingId::random();
        let forged = RecordingId::random();
        let m = two_speakers(&sink, victim).await;
        let key = manifest_key(forged);
        sink.put(&key, Bytes::from(serde_json::to_vec(&m).unwrap()))
            .await
            .unwrap();
        let before = sink.ops().len();
        assert!(matches!(
            finalize_from_key(&sink, Uuid::nil(), &key).await,
            Err(FinalizeError::NotAManifest(k)) if k == key.as_str()
        ));
        assert_eq!(sink.ops().len(), before);
        assert!(!parts(&sink, victim).is_empty());
        assert!(sink.object(manifest_key(victim).as_str()).is_none());
    }

    #[tokio::test]
    async fn failed_manifest_is_finalised_without_interrupted() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let key = manifest_key(rid);
        let mut m = two_speakers(&sink, rid).await;
        m.status = ManifestStatus::Failed;
        sink.put(&key, Bytes::from(serde_json::to_vec(&m).unwrap()))
            .await
            .unwrap();
        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert!(!m.interrupted);
    }

    #[tokio::test]
    async fn sink_failure_keeps_parts() {
        let sink = MemorySink::failing_after(2);
        let rid = RecordingId::random();
        let m = two_speakers(&sink, rid).await;
        let result = finalize(&sink, Uuid::nil(), m, false).await;
        assert!(matches!(result, Err(FinalizeError::Sink(_))));
        assert_eq!(parts(&sink, rid).len(), 2);
        assert!(sink.object(track_key(rid, a()).as_str()).is_none());
        assert!(sink.object(manifest_key(rid).as_str()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn transient_read_errors_do_not_fail_the_finalisation() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let m = two_speakers(&sink, rid).await;
        let key = stored_manifest(&sink, &m).await;
        sink.fail_gets(2);
        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        sink.fail_gets(2);
        let again = two_speakers(&sink, RecordingId::random()).await;
        let again = finalize(&sink, Uuid::nil(), again, false).await.unwrap();
        for (m, rid) in [(&m, rid), (&again, again.recording_id)] {
            assert_eq!(found(m, a()).lost_ms, 0);
            let audio = read_audio_packets(file(&sink, rid, a())).unwrap();
            assert_eq!(audio[..100], voices(100)[..]);
        }
    }

    #[tokio::test]
    async fn final_file_is_streamed_page_by_page() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let packet = vec![0x78; 200];
        let packets = vec![packet; 3000];
        let mut chunks = Vec::new();
        for i in 0..10 {
            chunks.push(store_chunk(&sink, rid, a(), 0, i, &packets).await);
        }
        let m = manifest(rid, 660_000, vec![track(a(), vec![segment(0, 0, chunks)])]);
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(found(&m, a()).duration_ms, 660_000);
        assert_eq!(last_granule(file(&sink, rid, a())), 660_000 * 48);
        assert!(
            sink.max_write_len() <= 64 * 1024,
            "{}",
            sink.max_write_len()
        );
        let len = file(&sink, rid, a()).len();
        assert!(len > 1024 * 1024, "{len}");
        assert!(
            sink.write_count() <= len / (64 * 1024) + 1,
            "{} writes for {len} bytes",
            sink.write_count()
        );
    }

    #[derive(Clone)]
    struct Faulty {
        inner: MemorySink,
        writes_left: Arc<AtomicUsize>,
        fail_delete: bool,
        aborted: Arc<AtomicBool>,
    }

    impl Faulty {
        fn new(writes_left: usize, fail_delete: bool) -> Self {
            Self {
                inner: MemorySink::default(),
                writes_left: Arc::new(AtomicUsize::new(writes_left)),
                fail_delete,
                aborted: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    fn injected() -> SinkError {
        SinkError::Backend(Box::new(io::Error::other("injected failure")))
    }

    struct FaultyWriter {
        inner: MemoryWriter,
        writes_left: Arc<AtomicUsize>,
        aborted: Arc<AtomicBool>,
    }

    impl RecordingSink for Faulty {
        type Writer = FaultyWriter;

        async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
            self.inner.put(key, body).await
        }

        async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
            self.inner.get(key).await
        }

        async fn create(&self, key: &ObjectKey) -> Result<FaultyWriter, SinkError> {
            Ok(FaultyWriter {
                inner: self.inner.create(key).await?,
                writes_left: Arc::clone(&self.writes_left),
                aborted: Arc::clone(&self.aborted),
            })
        }

        async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
            self.inner.list_prefixes().await
        }

        async fn list(&self, prefix: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
            self.inner.list(prefix).await
        }

        async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
            if self.fail_delete {
                return Err(injected());
            }
            self.inner.delete(key).await
        }

        async fn delete_prefix(&self, prefix: &ObjectKey) -> Result<(), SinkError> {
            if self.fail_delete {
                return Err(injected());
            }
            self.inner.delete_prefix(prefix).await
        }
    }

    impl SinkWriter for FaultyWriter {
        async fn write(&mut self, chunk: Bytes) -> Result<(), SinkError> {
            if self.writes_left.load(Ordering::Relaxed) == 0 {
                return Err(injected());
            }
            self.writes_left.fetch_sub(1, Ordering::Relaxed);
            self.inner.write(chunk).await
        }

        async fn finish(self) -> Result<(), SinkError> {
            self.inner.finish().await
        }

        async fn abort(self) -> Result<(), SinkError> {
            self.aborted.store(true, Ordering::Relaxed);
            self.inner.abort().await
        }
    }

    async fn stored_manifest(sink: &MemorySink, m: &Manifest) -> ObjectKey {
        let key = manifest_key(m.recording_id);
        sink.put(&key, Bytes::from(serde_json::to_vec(m).unwrap()))
            .await
            .unwrap();
        key
    }

    fn writes(sink: &MemorySink) -> usize {
        sink.ops()
            .iter()
            .filter(|op| op.starts_with("put ") || op.starts_with("create "))
            .count()
    }

    #[tokio::test]
    async fn complete_manifest_with_leftover_parts_is_cleaned() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let mut m = two_speakers(&sink, rid).await;
        m.status = ManifestStatus::Complete;
        let key = stored_manifest(&sink, &m).await;
        let unlisted = store_chunk(&sink, rid, a(), 7, 0, &voices(1)).await;
        let got = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert!(got.tracks.iter().all(|t| t.segments.is_empty()));
        assert_eq!(parts(&sink, rid), [unlisted.key.as_str()]);
        let stored: Manifest = serde_json::from_slice(&sink.object(key.as_str()).unwrap()).unwrap();
        assert_eq!(stored, got);
        let before = writes(&sink);
        assert_eq!(
            finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap(),
            got
        );
        assert_eq!(writes(&sink), before);
        assert_eq!(parts(&sink, rid).len(), 1);
    }

    #[tokio::test]
    async fn finalisation_deletes_only_the_chunks_it_folded() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let m = two_speakers(&sink, rid).await;
        let late = store_chunk(&sink, rid, b(), 0, 1, &voices(10)).await;
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert_eq!(parts(&sink, rid), [late.key.as_str()]);
        assert!(sink.ops().iter().all(
            |op| !op.starts_with("delete ") || op.starts_with(&format!("delete {rid}/parts/"))
        ));
    }

    #[tokio::test]
    async fn interrupted_recovery_folds_chunks_missing_from_the_manifest() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let c = pid(0x0c);
        let listed = store_chunk(&sink, rid, a(), 0, 0, &voices(50)).await;
        let m = manifest(
            rid,
            1000,
            vec![
                track(a(), vec![segment(0, 0, vec![listed])]),
                track(b(), Vec::new()),
            ],
        );
        let key = stored_manifest(&sink, &m).await;
        let later: Vec<Vec<u8>> = (50..150).map(voice).collect();
        store_chunk(&sink, rid, a(), 0, 1, &later[..50]).await;
        store_chunk(&sink, rid, a(), 0, 2, &later[50..]).await;
        store_chunk(&sink, rid, a(), 1, 0, &voices(25)).await;
        store_chunk(&sink, rid, c, 0, 0, &voices(30)).await;
        let stray = ObjectKey::new(&format!("{rid}/parts/notes.txt")).unwrap();
        sink.put(&stray, Bytes::from_static(b"x")).await.unwrap();

        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert!(m.interrupted);
        assert_eq!(m.duration_ms, 3500);
        let audio = read_audio_packets(file(&sink, rid, a())).unwrap();
        assert_eq!(audio[..150], voices(150)[..]);
        assert_eq!(audio[150..], voices(25)[..]);
        let recovered = found(&m, c);
        assert_eq!(recovered.file, Some(track_key(rid, c)));
        assert_eq!(recovered.duration_ms, 3500);
        let audio = read_audio_packets(file(&sink, rid, c)).unwrap();
        assert!(audio[..50].iter().all(|p| p == &SILENCE_FRAME));
        assert_eq!(audio[50..80], voices(30)[..]);
        assert_eq!(found(&m, b()).file, None);
        for t in &m.tracks {
            assert_eq!(t.lost_ms, 0, "{}", t.participant_id);
        }
        assert_eq!(parts(&sink, rid), [stray.as_str()]);
        let stored: Manifest = serde_json::from_slice(&sink.object(key.as_str()).unwrap()).unwrap();
        assert_eq!(stored, m);
    }

    #[tokio::test]
    async fn parts_cleanup_failure_still_returns_the_complete_manifest() {
        let sink = Faulty::new(usize::MAX, true);
        let rid = RecordingId::random();
        let m = two_speakers(&sink.inner, rid).await;
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(m.status, ManifestStatus::Complete);
        assert_eq!(parts(&sink.inner, rid).len(), 2);
        assert!(m.tracks.iter().all(|t| !t.segments.is_empty()));
        let stored: Manifest =
            serde_json::from_slice(&sink.inner.object(manifest_key(rid).as_str()).unwrap())
                .unwrap();
        assert_eq!(stored, m);
    }

    #[tokio::test]
    async fn failed_write_aborts_the_file_and_keeps_the_recording() {
        let sink = Faulty::new(2, false);
        let rid = RecordingId::random();
        let long = store_chunk(&sink.inner, rid, a(), 0, 0, &vec![vec![0x78; 200]; 1000]).await;
        let short = store_chunk(&sink.inner, rid, b(), 0, 0, &voices(50)).await;
        let m = manifest(
            rid,
            20_000,
            vec![
                track(a(), vec![segment(0, 0, vec![long])]),
                track(b(), vec![segment(0, 0, vec![short])]),
            ],
        );
        let key = stored_manifest(&sink.inner, &m).await;
        let result = finalize_from_key(&sink, Uuid::nil(), &key).await;
        assert!(matches!(result, Err(FinalizeError::Sink(_))));
        assert!(sink.aborted.load(Ordering::Relaxed));
        assert_eq!(sink.writes_left.load(Ordering::Relaxed), 0);
        assert_eq!(sink.inner.write_count(), 2);
        for who in [a(), b()] {
            assert!(sink.inner.object(track_key(rid, who).as_str()).is_none());
        }
        assert_eq!(parts(&sink.inner, rid).len(), 2);
        let stored: Manifest =
            serde_json::from_slice(&sink.inner.object(key.as_str()).unwrap()).unwrap();
        assert_eq!(stored.status, ManifestStatus::Recording);
        assert_eq!(stored, m);
    }

    #[tokio::test]
    async fn finalisation_sets_the_recording_duration() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let mut m = two_speakers(&sink, rid).await;
        m.duration_ms = 2990;
        m.ended_at = Some("2025-12-01T12:00:02.990Z".into());
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(m.duration_ms, 2980);
        assert_eq!(found(&m, a()).duration_ms, 2980);
        assert_eq!(m.ended_at.as_deref(), Some("2025-12-01T12:00:02.990Z"));
        let rid = RecordingId::random();
        let mut m = two_speakers(&sink, rid).await;
        m.duration_ms = 1500;
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        assert_eq!(m.duration_ms, 1520);
        assert_eq!(m.ended_at, None);
        for who in [a(), b()] {
            assert_eq!(last_granule(file(&sink, rid, who)), 72_960);
            assert_eq!(found(&m, who).lost_ms, 480);
        }
    }

    #[tokio::test]
    async fn interrupted_recovery_cuts_tracks_at_the_manifest_duration() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let mut m = two_speakers(&sink, rid).await;
        m.duration_ms = 1500;
        let key = stored_manifest(&sink, &m).await;
        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert!(m.interrupted);
        assert_eq!(m.duration_ms, 1520);
        let audio = read_audio_packets(file(&sink, rid, a())).unwrap();
        assert_eq!(audio, voices(76));
        for who in [a(), b()] {
            assert_eq!(last_granule(file(&sink, rid, who)), 72_960);
            assert_eq!(found(&m, who).duration_ms, 1520);
        }
    }

    #[tokio::test]
    async fn hostile_segments_never_lengthen_the_recording() {
        let rid = RecordingId::random();
        let base = Instant::now();
        let meta = RecordingMeta {
            id: rid,
            instance: Uuid::nil(),
            room_id: "room".into(),
            started: base,
            started_utc: SystemTime::UNIX_EPOCH,
            recorder: RecorderInfo {
                app_id: pid(0xaa),
                fingerprint: "12345".into(),
            },
            e2ee_required: false,
            drops: Arc::new(crate::sfu::tap::TapDrops::default()),
            shed: Arc::default(),
        };
        let mut rec = Recorder {
            ingest: Ingest::new(Clear, meta),
            base,
            out: Vec::new(),
        };
        rec.roster(0);
        let mut rtp = 0u32;
        for cycle in 0..30u32 {
            let start = u64::from(cycle) * 6_000;
            for _ in 0..150 {
                rec.send(a(), cycle + 1, rtp, start, voice(0));
                rtp = rtp.wrapping_add(960);
            }
            for i in 0..300u64 {
                rec.send(a(), cycle + 1, rtp, start + i * 20, voice(1));
                rtp = rtp.wrapping_add(960);
            }
        }
        for i in 0..9_000u32 {
            rec.send(b(), 99, i * 960, u64::from(i) * 20, voice(i as usize));
        }
        let at = rec.at(180_000);
        let mut out = rec.out;
        let m = rec.ingest.finish(at, &mut out);
        assert_eq!(m.duration_ms, 180_000);
        let sink = MemorySink::default();
        for output in out {
            if let IngestOutput::Chunk { key, bytes, .. } = output {
                sink.put(&key, bytes).await.unwrap();
            }
        }
        let m = finalize(&sink, Uuid::nil(), m, false).await.unwrap();
        for who in [a(), b()] {
            let granule = last_granule(file(&sink, rid, who));
            assert!(granule.abs_diff(180_000 * 48) <= 960, "{who}: {granule}");
            assert!(found(&m, who).duration_ms.abs_diff(180_000) <= 20);
        }
        let honest: Vec<Vec<u8>> = read_audio_packets(file(&sink, rid, b()))
            .unwrap()
            .into_iter()
            .filter(|p| p.as_slice() != SILENCE_FRAME)
            .collect();
        assert_eq!(honest.len(), 9_000);
        assert_eq!(honest, (0..9_000).map(voice).collect::<Vec<_>>());
        assert_eq!(found(&m, b()).lost_ms, 0);
    }

    #[tokio::test]
    async fn interrupted_recovery_derives_ended_at_from_the_duration() {
        let sink = MemorySink::default();
        let rid = RecordingId::random();
        let m = two_speakers(&sink, rid).await;
        let key = stored_manifest(&sink, &m).await;
        let m = finalize_from_key(&sink, Uuid::nil(), &key).await.unwrap();
        assert!(m.interrupted);
        assert_eq!(m.duration_ms, 3000);
        assert_eq!(m.ended_at.as_deref(), Some("2025-12-01T12:00:03.000Z"));
    }

    #[test]
    fn started_at_parses_back_to_the_same_instant() {
        for s in [
            "1970-01-01T00:00:00.000Z",
            "2025-12-01T12:00:00.000Z",
            "2024-02-29T23:59:59.999Z",
            "2000-03-01T00:00:00.001Z",
        ] {
            assert_eq!(
                parse_rfc3339_millis(s).map(rfc3339_millis).as_deref(),
                Some(s)
            );
        }
        for bad in [
            "",
            "2025-12-01T12:00:00Z",
            "2025-13-01T12:00:00.000Z",
            "2025-12-01T24:00:00.000Z",
            "2025-12-01T12:00:00.+00Z",
            "1969-12-31T23:59:59.999Z",
        ] {
            assert_eq!(parse_rfc3339_millis(bad), None, "{bad}");
        }
    }
}
