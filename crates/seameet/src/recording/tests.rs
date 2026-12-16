use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use ogg::reading::PacketReader;
use tempfile::TempDir;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{oneshot, Notify, RwLock, Semaphore};
use tokio::time::{interval, sleep, timeout, Instant};
use uuid::Uuid;

use super::key::{chunk_key, manifest_key, track_key};
use super::manifest::LEASE_TTL;
use super::manifest::{
    rfc3339_millis, Chunk, Lease, Manifest, ManifestStatus, Presence, RecorderInfo, Segment, Track,
    TrackStatus,
};
use super::opus::{read_audio_packets, stream_serial, OggOpusWriter, SILENCE_FRAME};
use super::recovery::{self, RECOVERY_QUIET};
use super::testing::{MemorySink, MemoryWriter};
use super::{
    FsSink, ObjectKey, RecorderDeps, RecordingError, RecordingSink, Recordings, SinkError,
    RECORDER_APP_NAME, RECORDER_APP_PURPOSE,
};
use crate::apps::test_client::{app_public, seal_frame};
use crate::apps::tests::{server, Peer, ROOM};
use crate::apps::{verify_announcement, SystemApps, SystemIdentityKey};
use crate::domain::{Admission, AppSpec, ParticipantId, RecordingId, Role};
use crate::server::{SeaMeetServer, SeaMeetServerBuilder};
use crate::server_event::ServerEvent;
use crate::sfu::tap::{room_tap, TapRegistry, TappedPacket};
use crate::signaling::engine::SignalingState;
use crate::signaling::message::{ParticipantStatus, RecordingStopReason};
use crate::signaling::SdpMessage;

const HOST: Option<&str> = Some("host");

struct RejectingSink;

impl RecordingSink for RejectingSink {
    type Writer = MemoryWriter;

    async fn put(&self, key: &ObjectKey, _: Bytes) -> Result<(), SinkError> {
        Err(SinkError::InvalidKey(key.to_string()))
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        Err(SinkError::NotFound(key.clone()))
    }

    async fn create(&self, key: &ObjectKey) -> Result<MemoryWriter, SinkError> {
        Err(SinkError::InvalidKey(key.to_string()))
    }

    async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
        Ok(Vec::new())
    }

    async fn list(&self, _: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
        Ok(Vec::new())
    }

    async fn delete(&self, _: &ObjectKey) -> Result<(), SinkError> {
        Ok(())
    }

    async fn delete_prefix(&self, _: &ObjectKey) -> Result<(), SinkError> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct PanicOnceSink {
    inner: MemorySink,
    panicked: Arc<AtomicBool>,
}

impl RecordingSink for PanicOnceSink {
    type Writer = MemoryWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        self.inner.put(key, body).await
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        self.inner.get(key).await
    }

    async fn create(&self, key: &ObjectKey) -> Result<MemoryWriter, SinkError> {
        if !self.panicked.swap(true, Ordering::SeqCst) {
            panic!("injected sink panic");
        }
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

#[derive(Clone)]
struct GatedSink {
    inner: MemorySink,
    entered: Arc<Notify>,
    gate: Arc<Semaphore>,
}

impl RecordingSink for GatedSink {
    type Writer = MemoryWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        self.inner.put(key, body).await
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        self.inner.get(key).await
    }

    async fn create(&self, key: &ObjectKey) -> Result<MemoryWriter, SinkError> {
        self.entered.notify_one();
        if let Ok(permit) = self.gate.acquire().await {
            permit.forget();
        }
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

const ENDPOINT: &str = "https://s3.example.invalid/secret-bucket";

#[derive(Clone, Default)]
struct FinalPutFails {
    inner: MemorySink,
}

impl RecordingSink for FinalPutFails {
    type Writer = MemoryWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        let complete = b"\"status\":\"complete\"";
        if body.windows(complete.len()).any(|w| w == complete) {
            return Err(SinkError::Backend(Box::new(std::io::Error::other(
                ENDPOINT,
            ))));
        }
        self.inner.put(key, body).await
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        self.inner.get(key).await
    }

    async fn create(&self, key: &ObjectKey) -> Result<MemoryWriter, SinkError> {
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

fn roles(builder: SeaMeetServerBuilder) -> SeaMeetServerBuilder {
    builder
        .event_capacity(4096)
        .on_authenticate(|req| async move {
            Ok(match req.token.as_deref() {
                Some("host") => Admission::anonymous().with_role(Role::Host),
                _ => Admission::anonymous(),
            })
        })
}

async fn recorded(dir: &TempDir) -> SeaMeetServer {
    let root = dir.path().to_owned();
    server(move |b| roles(b).recording_sink(FsSink::new(root))).await
}

fn start(peer: &Peer) {
    peer.send(&SdpMessage::StartRecording {
        from: peer.id(),
        room_id: ROOM.into(),
    });
}

fn stop(peer: &Peer) {
    peer.send(&SdpMessage::StopRecording {
        from: peer.id(),
        room_id: ROOM.into(),
    });
}

async fn expect<T>(peer: &mut Peer, f: impl Fn(&SdpMessage) -> Option<T>) -> T {
    if let Some(found) = peer.seen.iter().find_map(&f) {
        return found;
    }
    peer.until(f).await
}

async fn started(peer: &mut Peer) -> RecordingId {
    expect(peer, |m| match m {
        SdpMessage::RecordingStarted { recording, .. } => Some(recording.recording_id),
        _ => None,
    })
    .await
}

async fn attached(peer: &mut Peer) -> ParticipantId {
    expect(peer, |m| match m {
        SdpMessage::AppAttached { app, .. } => Some(app.id),
        _ => None,
    })
    .await
}

async fn stopped(peer: &mut Peer) -> RecordingStopReason {
    expect(peer, |m| match m {
        SdpMessage::RecordingStopped { reason, .. } => Some(*reason),
        _ => None,
    })
    .await
}

async fn detached(peer: &mut Peer) -> ParticipantId {
    expect(peer, |m| match m {
        SdpMessage::AppDetached { app_id, .. } => Some(*app_id),
        _ => None,
    })
    .await
}

async fn error(peer: &mut Peer, code: u16) -> String {
    expect(peer, |m| match m {
        SdpMessage::Error { code: c, message } if *c == code => Some(message.clone()),
        _ => None,
    })
    .await
}

async fn participants(peer: &mut Peer) -> Vec<ParticipantStatus> {
    let id = peer.id();
    peer.send(&SdpMessage::MuteAudio {
        from: id,
        room_id: ROOM.into(),
    });
    peer.until(|m| match m {
        SdpMessage::RoomStatus { participants, .. }
            if participants.iter().any(|p| p.id == id && p.audio_muted) =>
        {
            Some(participants.clone())
        }
        _ => None,
    })
    .await
}

fn app_keys(peer: &Peer, app: ParticipantId) -> usize {
    peer.seen
        .iter()
        .filter_map(|m| crate::apps::tests::app_announcement(m, app))
        .count()
}

async fn give_key(peer: &mut Peer, app: ParticipantId, raw: &[u8; 32]) {
    let announcement = expect(peer, |m| crate::apps::tests::app_announcement(m, app)).await;
    verify_announcement(app, &announcement).unwrap();
    peer.send(&SdpMessage::E2eeSenderKey {
        from: peer.id(),
        to: app,
        room_id: ROOM.into(),
        encrypted_key: peer
            .client
            .wrap_sender_key(&app_public(&announcement.public_key), raw),
        key_id: 0,
    });
    let announced = app_keys(peer, app);
    peer.client.rotate_ecdh();
    peer.announce();
    while app_keys(peer, app) == announced {
        peer.next().await;
    }
}

async fn event<T>(
    events: &mut broadcast::Receiver<ServerEvent>,
    wait: Duration,
    mut f: impl FnMut(ServerEvent) -> Option<T>,
) -> T {
    timeout(wait, async {
        loop {
            match events.recv().await {
                Ok(e) => {
                    if let Some(found) = f(e) {
                        return found;
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for a server event")
}

async fn finished(events: &mut broadcast::Receiver<ServerEvent>, wait: Duration) -> RecordingId {
    event(events, wait, |e| match e {
        ServerEvent::RecordingFinished { recording_id, .. } => Some(recording_id),
        _ => None,
    })
    .await
}

fn manifest(dir: &Path, id: RecordingId) -> Manifest {
    let raw = std::fs::read(dir.join(format!("{id}/manifest.json"))).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

fn track(manifest: &Manifest, who: ParticipantId) -> &Track {
    manifest
        .tracks
        .iter()
        .find(|t| t.participant_id == who)
        .expect("track")
}

fn file(dir: &Path, track: &Track) -> Bytes {
    let key = track.file.as_ref().expect("file");
    Bytes::from(std::fs::read(dir.join(key.as_str())).unwrap())
}

fn last_granule(bytes: Bytes) -> u64 {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let mut last = 0;
    while let Some(packet) = reader.read_packet().unwrap() {
        last = packet.absgp_page();
    }
    last
}

fn packet(from: ParticipantId, ssrc: u32, n: u8, at: Instant, payload: Vec<u8>) -> TappedPacket {
    TappedPacket {
        from,
        ssrc,
        rtp_ts: u32::from(n) * 960,
        received_at: at,
        payload: Bytes::from(payload),
    }
}

#[tokio::test]
async fn three_clients_recorded_end_to_end() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let mut a = Peer::join_with(&server, HOST).await;
    a.announce();
    let mut b = Peer::join(&server).await;
    b.announce();
    let mut c = Peer::join(&server).await;

    start(&a);
    let mut app = None;
    let mut rid = None;
    for peer in [&mut a, &mut b, &mut c] {
        rid = Some(started(peer).await);
        app = Some(attached(peer).await);
    }
    let (app, rid) = (app.unwrap(), rid.unwrap());

    const RAW_A: [u8; 32] = [0xA1; 32];
    const RAW_B: [u8; 32] = [0xB2; 32];
    give_key(&mut a, app, &RAW_A).await;
    give_key(&mut b, app, &RAW_B).await;

    let tap = room_tap(&server.recordings().taps, ROOM);
    let (a_id, b_id, c_id) = (a.id(), b.id(), c.id());
    let mut ticker = interval(Duration::from_millis(20));
    for n in 0..150u8 {
        ticker.tick().await;
        let now = Instant::now();
        let ctr = u32::from(n) + 1;
        tap.offer(|| {
            packet(
                a_id,
                1,
                n,
                now,
                seal_frame(&RAW_A, 0, a_id, ctr, &[], &[0x78, n]),
            )
        });
        tap.offer(|| {
            packet(
                b_id,
                2,
                n,
                now,
                seal_frame(&RAW_B, 0, b_id, ctr, &[], &[0x78, n]),
            )
        });
        tap.offer(|| packet(c_id, 3, n, now, vec![0x78, n]));
    }

    stop(&a);
    for peer in [&mut a, &mut b, &mut c] {
        assert_eq!(stopped(peer).await, RecordingStopReason::Stopped);
        assert_eq!(detached(peer).await, app);
    }
    assert_eq!(finished(&mut events, Duration::from_secs(5)).await, rid);

    let manifest = manifest(dir.path(), rid);
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert_eq!(manifest.stop_reason, Some(RecordingStopReason::Stopped));
    assert_eq!(manifest.tracks.len(), 3);
    for who in [a_id, b_id] {
        let t = track(&manifest, who);
        assert_eq!(t.status, TrackStatus::Ok);
        assert!(t.e2ee);
        assert!(t.packets >= 100, "{} packets", t.packets);
        assert!(t.first_decrypted_ms.is_some());
    }
    let clear = track(&manifest, c_id);
    assert!(!clear.e2ee);
    assert!(clear.packets >= 100);

    let injected: Vec<Vec<u8>> = (0..150u8).map(|n| vec![0x78, n]).collect();
    let mut granules = Vec::new();
    for t in &manifest.tracks {
        let bytes = file(dir.path(), t);
        let audio: Vec<Vec<u8>> = read_audio_packets(bytes.clone())
            .unwrap()
            .into_iter()
            .filter(|p| p.as_slice() != SILENCE_FRAME)
            .collect();
        assert_eq!(audio, injected, "{}", t.participant_id);
        granules.push(last_granule(bytes));
    }
    assert!(granules.windows(2).all(|w| w[0] == w[1]), "{granules:?}");
    assert!(!dir.path().join(format!("{rid}/parts")).exists());
}

#[tokio::test]
async fn second_start_is_409_and_keeps_the_first() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    start(&a);
    start(&a);
    assert_eq!(error(&mut a, 409).await, "recording: already recording");
    let first = started(&mut a).await;
    attached(&mut a).await;
    participants(&mut a).await;
    let attaches = a
        .seen
        .iter()
        .filter(|m| matches!(m, SdpMessage::AppAttached { .. }))
        .count();
    assert_eq!(attaches, 1);
    assert_eq!(server.stop_recording(ROOM).await.unwrap(), first);
}

#[tokio::test]
async fn stop_without_recording_is_404() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    stop(&a);
    assert_eq!(error(&mut a, 404).await, "recording: not recording");
}

#[tokio::test]
async fn rust_api_starts_and_stops() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let _a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    let (rid, key) = event(&mut events, Duration::from_secs(2), |e| match e {
        ServerEvent::RecordingStarted {
            recording_id,
            room_id,
            manifest_key,
        } if room_id == ROOM => Some((recording_id, manifest_key)),
        _ => None,
    })
    .await;
    assert_eq!(rid, id);
    assert_eq!(key.as_str(), format!("{id}/manifest.json"));
    assert!(matches!(
        server.start_recording(ROOM).await,
        Err(RecordingError::AlreadyRecording(room)) if room == ROOM
    ));
    assert_eq!(server.stop_recording(ROOM).await.unwrap(), id);
    assert!(matches!(
        server.stop_recording(ROOM).await,
        Err(RecordingError::NotRecording(room)) if room == ROOM
    ));
    assert!(matches!(
        server.start_recording("nope").await,
        Err(RecordingError::RoomNotFound(room)) if room == "nope"
    ));
}

#[tokio::test]
async fn shutdown_finalises_active_recordings() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let recordings = server.recordings();
    let mut a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    started(&mut a).await;

    timeout(
        Duration::from_secs(5),
        server.run_until(std::future::ready(())),
    )
    .await
    .expect("run_until did not return")
    .unwrap();

    assert_eq!(manifest(dir.path(), id).status, ManifestStatus::Complete);
    assert!(matches!(
        recordings.start(ROOM).await,
        Err(RecordingError::Stopped)
    ));
}

#[tokio::test]
async fn controller_task_ends_once_shutdown_has_drained() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join(&server).await;
    server.start_recording(ROOM).await.unwrap();
    started(&mut a).await;
    let commands = server.recordings().commands.expect("recorder");
    assert!(!commands.is_closed());

    timeout(
        Duration::from_secs(5),
        server.run_until(std::future::ready(())),
    )
    .await
    .expect("run_until did not return")
    .unwrap();

    timeout(Duration::from_secs(5), commands.closed())
        .await
        .expect("controller still running after shutdown");
}

#[tokio::test]
async fn last_participant_leaving_stops_and_finalises() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let mut a = Peer::join(&server).await;
    let b = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    started(&mut a).await;
    drop(a);
    drop(b);
    assert_eq!(finished(&mut events, Duration::from_secs(3)).await, id);
    let manifest = manifest(dir.path(), id);
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert_eq!(manifest.stop_reason, Some(RecordingStopReason::RoomClosed));
    assert_eq!(manifest.tracks.len(), 2);
    assert!(manifest
        .tracks
        .iter()
        .flat_map(|t| &t.presence)
        .all(|p| p.to_ms.is_some()));
}

#[tokio::test]
async fn host_leaving_does_not_stop_the_recording() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    start(&a);
    let id = started(&mut a).await;
    started(&mut b).await;
    drop(a);
    let recording = b
        .until(|m| match m {
            SdpMessage::RoomStatus {
                participants,
                recording,
                ..
            } if participants.len() == 1 => Some(recording.clone()),
            _ => None,
        })
        .await;
    assert_eq!(recording.map(|r| r.recording_id), Some(id));
    stop(&b);
    assert_eq!(error(&mut b, 403).await, "recording: host role required");
    assert_eq!(server.stop_recording(ROOM).await.unwrap(), id);
}

#[tokio::test]
async fn late_joiner_sees_recording_and_recorder() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    start(&a);
    let id = started(&mut a).await;
    attached(&mut a).await;
    let mut d = Peer::join(&server).await;
    let (recording, apps) = expect(&mut d, |m| match m {
        SdpMessage::RoomStatus {
            recording, apps, ..
        } => Some((recording.clone(), apps.clone())),
        _ => None,
    })
    .await;
    assert_eq!(recording.map(|r| r.recording_id), Some(id));
    assert_eq!(apps[0].name, "Recorder");
    assert_eq!(apps[0].purpose, "Records one audio track per participant");
}

#[tokio::test]
async fn undecryptable_participant_is_reported_to_hosts() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    b.announce();
    participants(&mut b).await;
    start(&a);
    started(&mut a).await;
    let tap = room_tap(&server.recordings().taps, ROOM);
    let b_id = b.id();
    let now = Instant::now();
    for i in 0..120u8 {
        let at = now + Duration::from_millis(100) * u32::from(i);
        let ctr = u32::from(i) + 1;
        tap.offer(|| {
            packet(
                b_id,
                2,
                i,
                at,
                seal_frame(&[9; 32], 0, b_id, ctr, &[], &[0x78, i]),
            )
        });
    }
    let message = error(&mut a, 424).await;
    assert!(message.contains(&b_id.to_string()), "{message}");
    participants(&mut b).await;
    assert!(!b
        .seen
        .iter()
        .any(|m| matches!(m, SdpMessage::Error { code: 424, .. })));
}

#[tokio::test]
async fn missed_key_rotation_is_reported_asked_for_again_and_listed() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    b.announce();
    start(&a);
    let id = started(&mut a).await;
    let app = attached(&mut b).await;
    const OLD: [u8; 32] = [0xB0; 32];
    const NEW: [u8; 32] = [0xB1; 32];
    give_key(&mut b, app, &OLD).await;

    let tap = room_tap(&server.recordings().taps, ROOM);
    let b_id = b.id();
    let base = Instant::now();
    let frame = |at_ms: u64, raw: &[u8; 32], key_id: u32, ctr: u32| TappedPacket {
        from: b_id,
        ssrc: 2,
        rtp_ts: (at_ms * 48) as u32,
        received_at: base + Duration::from_millis(at_ms),
        payload: Bytes::from(seal_frame(raw, key_id, b_id, ctr, &[], &[0x78, ctr as u8])),
    };
    for n in 0..50 {
        tap.offer(|| frame(u64::from(n) * 20, &OLD, 0, n + 1));
    }
    let announced = app_keys(&b, app);
    for n in 0..120 {
        tap.offer(|| frame(1_000 + u64::from(n) * 100, &NEW, 1, n + 1));
    }
    assert_eq!(
        error(&mut a, 424).await,
        format!("recording: cannot decrypt audio from {b_id}")
    );

    while app_keys(&b, app) == announced {
        b.next().await;
    }
    let announcement = b
        .seen
        .iter()
        .filter_map(|m| crate::apps::tests::app_announcement(m, app))
        .next_back()
        .expect("announcement");
    b.send(&SdpMessage::E2eeSenderKey {
        from: b_id,
        to: app,
        room_id: ROOM.into(),
        encrypted_key: b
            .client
            .wrap_sender_key(&app_public(&announcement.public_key), &NEW),
        key_id: 1,
    });
    let mut ticker = interval(Duration::from_millis(20));
    for n in 0..50 {
        ticker.tick().await;
        tap.offer(|| frame(13_000 + u64::from(n) * 20, &NEW, 1, n + 121));
    }

    server.stop_recording(ROOM).await.unwrap();
    assert_eq!(finished(&mut events, Duration::from_secs(5)).await, id);
    let manifest = manifest(dir.path(), id);
    let t = track(&manifest, b_id);
    assert_eq!(t.status, TrackStatus::Ok);
    assert!(t.packets > 50, "{} packets", t.packets);
    let [gap] = t.undecryptable.as_slice() else {
        panic!("expected one gap, got {:?}", t.undecryptable);
    };
    let lost = gap.to_ms - gap.from_ms;
    assert!((11_900..13_000).contains(&lost), "{lost} ms");
    assert!(t.file.is_some());
}

#[tokio::test]
async fn dropped_audio_is_reported_to_hosts_once() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    start(&a);
    started(&mut a).await;
    let tap = room_tap(&server.recordings().taps, ROOM);
    tap.degrade();
    tap.degrade();
    assert_eq!(
        error(&mut a, 503).await,
        "recording: degraded, audio dropped"
    );
    participants(&mut a).await;
    participants(&mut b).await;
    let notices = |p: &Peer| {
        p.seen
            .iter()
            .filter(|m| matches!(m, SdpMessage::Error { code: 503, .. }))
            .count()
    };
    assert_eq!((notices(&a), notices(&b)), (1, 0));
}

#[tokio::test]
async fn abusive_track_is_dropped_and_the_others_are_recorded() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let mut a = Peer::join_with(&server, HOST).await;
    let b = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    let tap = room_tap(&server.recordings().taps, ROOM);
    let (a_id, b_id) = (a.id(), b.id());
    let now = Instant::now();
    for i in 0..1000u32 {
        let at = now + Duration::from_micros(2_500) * i;
        tap.offer(|| TappedPacket {
            from: b_id,
            ssrc: 2,
            rtp_ts: i * 120,
            received_at: at,
            payload: Bytes::from(vec![0x80; 1400]),
        });
        if i % 8 == 0 {
            let n = (i / 8) as u8;
            tap.offer(|| packet(a_id, 1, n, at, vec![0x78, n]));
        }
    }
    let message = error(&mut a, 503).await;
    assert_eq!(
        message,
        format!("recording: degraded, no longer recording audio from {b_id}")
    );
    server.stop_recording(ROOM).await.unwrap();
    assert_eq!(finished(&mut events, Duration::from_secs(5)).await, id);

    let manifest = manifest(dir.path(), id);
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert_eq!(track(&manifest, b_id).status, TrackStatus::Dropped);
    let honest = track(&manifest, a_id);
    assert_eq!(honest.status, TrackStatus::Ok);
    assert_eq!(honest.packets, 125);
    let audio: Vec<Vec<u8>> = read_audio_packets(file(dir.path(), honest))
        .unwrap()
        .into_iter()
        .filter(|p| p.as_slice() != SILENCE_FRAME)
        .collect();
    assert_eq!(audio, (0..125u8).map(|n| vec![0x78, n]).collect::<Vec<_>>());
}

#[tokio::test]
async fn sink_failure_stops_and_clears_the_banner() {
    let server = server(|b| roles(b).recording_sink(RejectingSink)).await;
    let mut events = server.events();
    let mut a = Peer::join_with(&server, HOST).await;
    start(&a);
    let id = started(&mut a).await;
    let app = attached(&mut a).await;
    timeout(Duration::from_secs(5), async {
        assert_eq!(stopped(&mut a).await, RecordingStopReason::Failed);
        assert_eq!(detached(&mut a).await, app);
        assert_eq!(
            error(&mut a, 507).await,
            "recording: storage failed, recording stopped"
        );
    })
    .await
    .expect("failure not reported within 5 s");
    let failed = event(&mut events, Duration::from_secs(5), |e| match e {
        ServerEvent::RecordingFailed { recording_id, .. } => Some(recording_id),
        _ => None,
    })
    .await;
    assert_eq!(failed, id);
}

#[tokio::test]
async fn finalisation_failure_is_reported_to_hosts_without_backend_text() {
    let server = server(|b| roles(b).recording_sink(FinalPutFails::default())).await;
    let mut events = server.events();
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    start(&a);
    let id = started(&mut a).await;
    stop(&a);
    assert_eq!(stopped(&mut a).await, RecordingStopReason::Stopped);
    let reason = event(&mut events, Duration::from_secs(10), |e| match e {
        ServerEvent::RecordingFailed {
            recording_id,
            reason,
            ..
        } if recording_id == id => Some(reason),
        _ => None,
    })
    .await;
    assert_eq!(
        reason,
        format!("finalise {id}/manifest.json: storage backend error")
    );
    assert_eq!(
        error(&mut a, 500).await,
        "recording: finalisation failed, recording kept"
    );
    participants(&mut b).await;
    assert!(!b
        .seen
        .iter()
        .any(|m| matches!(m, SdpMessage::Error { code: 500, .. })));
}

#[tokio::test]
async fn failed_finalisation_stores_a_manifest_listing_every_uploaded_chunk() {
    let sink = FinalPutFails::default();
    let stored = sink.inner.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let mut events = server.events();
    let a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    let tap = room_tap(&server.recordings().taps, ROOM);
    let a_id = a.id();
    let now = Instant::now();
    for n in 0..50u8 {
        let at = now + Duration::from_millis(20) * u32::from(n);
        tap.offer(|| packet(a_id, 1, n, at, vec![0x78, n]));
    }
    server.stop_recording(ROOM).await.unwrap();
    event(&mut events, Duration::from_secs(10), |e| match e {
        ServerEvent::RecordingFailed { recording_id, .. } if recording_id == id => Some(()),
        _ => None,
    })
    .await;

    let raw = stored.object(manifest_key(id).as_str()).expect("manifest");
    let manifest: Manifest = serde_json::from_slice(&raw).unwrap();
    assert_eq!(manifest.status, ManifestStatus::Failed);
    assert_eq!(manifest.stop_reason, Some(RecordingStopReason::Stopped));
    assert_eq!(
        manifest.failure,
        Some(format!(
            "finalise {id}/manifest.json: storage backend error"
        ))
    );
    let chunks: Vec<&Chunk> = track(&manifest, a_id)
        .segments
        .iter()
        .flat_map(|s| &s.chunks)
        .collect();
    assert_eq!(chunks.iter().map(|c| c.samples).sum::<u64>(), 50 * 960);
    for chunk in chunks {
        assert!(stored.object(chunk.key.as_str()).is_some(), "{}", chunk.key);
    }
}

#[tokio::test]
async fn no_sink_answers_501() {
    let server = server(roles).await;
    let mut a = Peer::join_with(&server, HOST).await;
    start(&a);
    assert_eq!(
        error(&mut a, 501).await,
        "recording: not available on this server"
    );
    assert!(matches!(
        server.start_recording(ROOM).await,
        Err(RecordingError::NoSink)
    ));
}

#[tokio::test]
async fn recording_never_changes_participant_media_state() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    let mut b = Peer::join(&server).await;
    let before = participants(&mut a).await;
    start(&a);
    started(&mut a).await;
    let app = attached(&mut a).await;
    let during = participants(&mut a).await;
    stop(&a);
    stopped(&mut a).await;
    detached(&mut a).await;
    let after = participants(&mut a).await;
    participants(&mut b).await;
    assert_eq!(before, during);
    assert_eq!(before, after);
    assert!(before.iter().all(|p| p.id != app));
    for msg in a.seen.iter().chain(&b.seen) {
        assert!(!matches!(msg, SdpMessage::RequestRenegotiation { .. }));
        assert!(!matches!(msg, SdpMessage::SourceRouted { from, .. } if *from == app));
    }
}

#[test]
fn recorder_app_spec_is_valid() {
    let spec = AppSpec::new(RECORDER_APP_NAME, RECORDER_APP_PURPOSE).unwrap();
    assert_eq!(spec.name(), RECORDER_APP_NAME);
    assert_eq!(spec.purpose(), RECORDER_APP_PURPOSE);
}

#[tokio::test]
async fn live_recording_is_never_finalised() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut events = server.events();
    let _a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    let key = format!("{id}/manifest.json");
    assert!(matches!(
        server.finalize_recording(&key).await,
        Err(RecordingError::AlreadyRecording(room)) if room == ROOM
    ));
    server.stop_recording(ROOM).await.unwrap();
    assert_eq!(finished(&mut events, Duration::from_secs(5)).await, id);
    let manifest = server.finalize_recording(&key).await.unwrap();
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert!(!manifest.interrupted);
}

#[tokio::test]
async fn stop_then_start_never_fails_the_new_recording() {
    let dir = TempDir::new().unwrap();
    let server = recorded(&dir).await;
    let mut a = Peer::join_with(&server, HOST).await;
    start(&a);
    let first = started(&mut a).await;
    a.seen.clear();
    stop(&a);
    start(&a);
    assert_eq!(stopped(&mut a).await, RecordingStopReason::Stopped);
    assert_eq!(error(&mut a, 409).await, "recording: already recording");
    participants(&mut a).await;
    for msg in &a.seen {
        match msg {
            SdpMessage::RecordingStarted { recording, .. } => {
                panic!("unexpected start {}", recording.recording_id)
            }
            SdpMessage::RecordingStopped {
                recording_id,
                reason,
                ..
            } => {
                assert_eq!(*recording_id, first);
                assert_eq!(*reason, RecordingStopReason::Stopped);
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn supervisor_panic_frees_the_recording() {
    let server = server(|b| roles(b).recording_sink(PanicOnceSink::default())).await;
    let mut events = server.events();
    let mut a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    started(&mut a).await;
    let a_id = a.id();
    room_tap(&server.recordings().taps, ROOM)
        .offer(|| packet(a_id, 1, 0, Instant::now(), vec![0x78, 0]));
    server.stop_recording(ROOM).await.unwrap();
    let failed = event(&mut events, Duration::from_secs(5), |e| match e {
        ServerEvent::RecordingFailed {
            recording_id,
            room_id,
            manifest_key,
            ..
        } => Some((recording_id, room_id, manifest_key)),
        _ => None,
    })
    .await;
    assert_eq!(failed.0, id);
    assert_eq!(failed.1, ROOM);
    assert_eq!(failed.2.as_str(), format!("{id}/manifest.json"));
    let key = format!("{id}/manifest.json");
    let manifest = timeout(Duration::from_secs(5), async {
        loop {
            match server.finalize_recording(&key).await {
                Err(RecordingError::AlreadyRecording(_)) => tokio::task::yield_now().await,
                other => return other,
            }
        }
    })
    .await
    .expect("recording never released after the panic")
    .unwrap();
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert_eq!(
        server.start_recording(ROOM).await.map(|_| ()).ok(),
        Some(())
    );
}

async fn interrupted(sink: &MemorySink, who: ParticipantId, audio: &[Vec<u8>]) -> RecordingId {
    interrupted_at(sink, who, audio, "2025-12-01T12:00:00.000Z").await
}

async fn interrupted_at(
    sink: &MemorySink,
    who: ParticipantId,
    audio: &[Vec<u8>],
    started_at: &str,
) -> RecordingId {
    let rid = RecordingId::random();
    let mut ogg = OggOpusWriter::new(stream_serial(who));
    for packet in audio {
        ogg.push(packet, 960).unwrap();
    }
    let key = chunk_key(rid, who, 0, 0);
    sink.put(&key, Bytes::from(ogg.finish().unwrap()))
        .await
        .unwrap();
    let manifest = Manifest {
        version: 1,
        recording_id: rid,
        room_id: ROOM.into(),
        status: ManifestStatus::Recording,
        started_at: started_at.into(),
        ended_at: None,
        duration_ms: 20 * audio.len() as u64,
        stop_reason: None,
        interrupted: false,
        recorder: RecorderInfo {
            app_id: ParticipantId::random(),
            fingerprint: "12345".into(),
        },
        failure: None,
        dropped_packets: 0,
        tracks_capped: false,
        tracks: vec![Track {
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
            packets: audio.len() as u64,
            discarded_packets: 0,
            lost_ms: 0,
            undecryptable: Vec::new(),
            segments: vec![Segment {
                index: 0,
                start_ms: 0,
                chunks: vec![Chunk {
                    key,
                    samples: 960 * audio.len() as u64,
                }],
            }],
        }],
        events: Vec::new(),
        lease: None,
    };
    sink.put(
        &manifest_key(rid),
        Bytes::from(serde_json::to_vec(&manifest).unwrap()),
    )
    .await
    .unwrap();
    rid
}

#[tokio::test]
async fn concurrent_finalisation_of_one_recording_is_refused() {
    let sink = GatedSink {
        inner: MemorySink::default(),
        entered: Arc::new(Notify::new()),
        gate: Arc::new(Semaphore::new(0)),
    };
    let handle = sink.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..50u8).map(|n| vec![0x78, n]).collect();
    let rid = interrupted(&handle.inner, who, &audio).await;
    let key = format!("{rid}/manifest.json");
    let recordings = server.recordings();
    let first_key = key.clone();
    let first = tokio::spawn(async move { recordings.finalize(&first_key).await });
    timeout(Duration::from_secs(5), handle.entered.notified())
        .await
        .expect("first finalisation never reached the sink");
    let second = timeout(Duration::from_secs(5), server.finalize_recording(&key))
        .await
        .expect("second finalisation was not refused");
    assert!(
        matches!(&second, Err(RecordingError::Busy(k)) if k.as_str() == key),
        "{second:?}"
    );
    handle.gate.add_permits(Semaphore::MAX_PERMITS);
    let manifest = timeout(Duration::from_secs(5), first)
        .await
        .expect("first finalisation never finished")
        .unwrap()
        .unwrap();
    assert_eq!(manifest.status, ManifestStatus::Complete);
    let bytes = handle
        .inner
        .object(track_key(rid, who).as_str())
        .expect("file");
    assert_eq!(read_audio_packets(bytes).unwrap(), audio);
    let again = server.finalize_recording(&key).await.unwrap();
    assert_eq!(again, manifest);
}

#[tokio::test]
async fn recordings_are_listed_and_only_ended_ones_deleted() {
    let sink = MemorySink::default();
    let handle = sink.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let recordings = server.recordings();
    let who = ParticipantId::random();
    let crashed = interrupted(&handle, who, &[vec![0x78, 1]]).await;
    handle
        .put(&ObjectKey::new("junk/x").unwrap(), Bytes::from_static(b"x"))
        .await
        .unwrap();
    let _a = Peer::join(&server).await;
    let live = server.start_recording(ROOM).await.unwrap();
    let listed = timeout(Duration::from_secs(5), async {
        loop {
            let listed = recordings.list().await.unwrap();
            if listed.len() == 2 {
                return listed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live recording never listed");
    let mut ids: Vec<RecordingId> = listed.iter().map(|m| m.recording_id).collect();
    ids.sort_by_key(|id| *id.as_uuid());
    let mut expected = vec![crashed, live];
    expected.sort_by_key(|id| *id.as_uuid());
    assert_eq!(ids, expected);
    assert!(listed.iter().all(|m| m.status == ManifestStatus::Recording));

    assert!(matches!(
        recordings.delete(live).await,
        Err(RecordingError::AlreadyRecording(room)) if room == ROOM
    ));
    recordings.delete(crashed).await.unwrap();
    let prefix = format!("{crashed}/");
    assert!(!handle.keys().iter().any(|k| k.starts_with(&prefix)));
    assert!(handle.object("junk/x").is_some());
    let left = recordings.list().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].recording_id, live);
}

#[tokio::test]
async fn delete_waits_for_a_running_finalisation() {
    let sink = GatedSink {
        inner: MemorySink::default(),
        entered: Arc::new(Notify::new()),
        gate: Arc::new(Semaphore::new(0)),
    };
    let handle = sink.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let who = ParticipantId::random();
    let rid = interrupted(&handle.inner, who, &[vec![0x78, 1]]).await;
    let key = format!("{rid}/manifest.json");
    let recordings = server.recordings();
    let finalizing = recordings.clone();
    let first = tokio::spawn(async move { finalizing.finalize(&key).await });
    timeout(Duration::from_secs(5), handle.entered.notified())
        .await
        .expect("finalisation never reached the sink");
    assert!(matches!(
        recordings.delete(rid).await,
        Err(RecordingError::Busy(k)) if k == manifest_key(rid)
    ));
    handle.gate.add_permits(Semaphore::MAX_PERMITS);
    first.await.unwrap().unwrap();
    recordings.delete(rid).await.unwrap();
    assert!(recordings.list().await.unwrap().is_empty());
    assert!(handle.inner.keys().is_empty());
}

fn stored(sink: &MemorySink, id: RecordingId) -> Manifest {
    let raw = sink.object(manifest_key(id).as_str()).expect("manifest");
    serde_json::from_slice(&raw).unwrap()
}

async fn unlisted_chunk(
    sink: &MemorySink,
    rid: RecordingId,
    who: ParticipantId,
    audio: &[Vec<u8>],
) {
    let mut ogg = OggOpusWriter::new(stream_serial(who));
    for packet in audio {
        ogg.push(packet, 960).unwrap();
    }
    sink.put(
        &chunk_key(rid, who, 0, 1),
        Bytes::from(ogg.finish().unwrap()),
    )
    .await
    .unwrap();
}

fn recorder(sink: MemorySink) -> Recordings {
    let state = Arc::new(RwLock::new(SignalingState::new()));
    super::spawn(
        sink,
        RecorderDeps {
            apps: SystemApps::new(Arc::clone(&state), SystemIdentityKey::generate()),
            state,
            taps: TapRegistry::default(),
            events: broadcast::channel(16).0,
        },
    )
}

#[tokio::test]
async fn recover_finalises_an_interrupted_recording_with_every_uploaded_chunk() {
    let sink = MemorySink::default();
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..80u8).map(|n| vec![0x78, n]).collect();
    let rid = interrupted(&sink, who, &audio[..50]).await;
    unlisted_chunk(&sink, rid, who, &audio[50..]).await;
    let recordings = recorder(sink.clone());

    let recovered = recordings.recover().await.unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].recording_id, rid);
    assert_eq!(recovered[0].status, ManifestStatus::Complete);
    assert!(recovered[0].interrupted);
    assert_eq!(recovered[0].duration_ms, 1_600);
    assert_eq!(stored(&sink, rid), recovered[0]);
    let bytes = sink.object(track_key(rid, who).as_str()).expect("file");
    assert_eq!(read_audio_packets(bytes).unwrap(), audio);
    let parts = format!("{rid}/parts/");
    assert!(!sink.keys().iter().any(|k| k.starts_with(&parts)));
    assert!(recordings.recover().await.unwrap().is_empty());
}

#[tokio::test]
async fn recovery_never_touches_a_recording_that_is_live_here() {
    let sink = MemorySink::default();
    let handle = sink.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let mut events = server.events();
    let _a = Peer::join(&server).await;
    let id = server.start_recording(ROOM).await.unwrap();
    let commands = server.recordings().commands.expect("recorder");

    let later = SystemTime::now() + Duration::from_secs(3_600);
    let pass = recovery::pass(&handle, Uuid::new_v4(), &commands, later)
        .await
        .unwrap();
    assert!(pass.finalised.is_empty());
    assert!(pass.recent.is_empty());
    assert_eq!(stored(&handle, id).status, ManifestStatus::Recording);

    server.stop_recording(ROOM).await.unwrap();
    assert_eq!(finished(&mut events, Duration::from_secs(5)).await, id);
    let manifest = stored(&handle, id);
    assert_eq!(manifest.status, ManifestStatus::Complete);
    assert!(!manifest.interrupted);
}

#[tokio::test(start_paused = true)]
async fn startup_recovery_waits_until_a_recent_manifest_has_gone_quiet() {
    let sink = MemorySink::default();
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..50u8).map(|n| vec![0x78, n]).collect();
    let now = rfc3339_millis(SystemTime::now());
    let dead = interrupted_at(&sink, who, &audio, &now).await;
    let live = interrupted_at(&sink, who, &audio, &now).await;
    let recordings = recorder(sink.clone());
    assert!(recordings.recover().await.unwrap().is_empty());

    recordings.recover_at_startup();
    sleep(RECOVERY_QUIET / 2).await;
    assert_eq!(stored(&sink, dead).status, ManifestStatus::Recording);
    let mut heartbeat = stored(&sink, live);
    heartbeat.duration_ms += 30_000;
    sink.put(
        &manifest_key(live),
        Bytes::from(serde_json::to_vec(&heartbeat).unwrap()),
    )
    .await
    .unwrap();

    timeout(RECOVERY_QUIET, async {
        while stored(&sink, dead).status != ManifestStatus::Complete {
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("interrupted recording never finalised");
    assert!(stored(&sink, dead).interrupted);
    assert_eq!(stored(&sink, live), heartbeat);
    assert!(sink.object(chunk_key(live, who, 0, 0).as_str()).is_some());
}

#[tokio::test]
async fn server_start_finalises_interrupted_recordings() {
    let sink = MemorySink::default();
    let handle = sink.clone();
    let server = server(move |b| roles(b).recording_sink(sink)).await;
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..50u8).map(|n| vec![0x78, n]).collect();
    let rid = interrupted(&handle, who, &audio).await;
    assert_eq!(stored(&handle, rid).status, ManifestStatus::Recording);

    let (stop, stopped) = oneshot::channel::<()>();
    let run = server.run_until(async {
        let _ = stopped.await;
    });
    let recovered = async {
        let found = timeout(Duration::from_secs(5), async {
            while stored(&handle, rid).status != ManifestStatus::Complete {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let _ = stop.send(());
        found
    };
    let (stopped, found) = tokio::join!(run, recovered);
    stopped.unwrap();
    found.expect("interrupted recording not finalised at start");
    assert!(stored(&handle, rid).interrupted);
}

async fn lease_manifest(sink: &MemorySink, rid: RecordingId, lease: Lease) -> Manifest {
    let mut manifest = stored(sink, rid);
    manifest.lease = Some(lease);
    sink.put(
        &manifest_key(rid),
        Bytes::from(serde_json::to_vec(&manifest).unwrap()),
    )
    .await
    .unwrap();
    manifest
}

#[tokio::test]
async fn recover_leaves_a_recording_leased_by_another_live_process_untouched() {
    let sink = MemorySink::default();
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..50u8).map(|n| vec![0x78, n]).collect();
    let rid = interrupted(&sink, who, &audio).await;
    let lease = Lease::new(Uuid::new_v4(), SystemTime::now());
    let leased = lease_manifest(&sink, rid, lease).await;
    let recordings = recorder(sink.clone());

    assert!(recordings.recover().await.unwrap().is_empty());
    assert_eq!(stored(&sink, rid), leased);
    assert!(sink.object(chunk_key(rid, who, 0, 0).as_str()).is_some());
}

#[tokio::test]
async fn recover_takes_over_a_recording_whose_foreign_lease_expired() {
    let sink = MemorySink::default();
    let who = ParticipantId::random();
    let audio: Vec<Vec<u8>> = (0..50u8).map(|n| vec![0x78, n]).collect();
    let rid = interrupted(&sink, who, &audio).await;
    let past = SystemTime::now() - Duration::from_secs(60);
    let lease = Lease::new(Uuid::new_v4(), past - LEASE_TTL);
    lease_manifest(&sink, rid, lease).await;
    let recordings = recorder(sink.clone());

    let recovered = recordings.recover().await.unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].status, ManifestStatus::Complete);
    assert_eq!(recovered[0].lease, None);
    assert_eq!(stored(&sink, rid).lease, None);
}
