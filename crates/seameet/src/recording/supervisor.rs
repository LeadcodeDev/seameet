use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::{broadcast, mpsc, oneshot, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::warn;
use uuid::Uuid;

use super::controller::{Command, Reply};
use super::finalize::finalize;
use super::ingest::{Decrypt, Ingest, IngestOutput, RecordingMeta};
use super::key::{manifest_key, ObjectKey};
use super::manifest::{Manifest, ManifestStatus, RecorderInfo};
use super::sink::{put_with_retry, RecordingSink};
use super::storage::{run_storage, ShedTracks, StorageFailure, StorageJob};
use super::{RecordingError, ROSTER_TICK, STORAGE_QUEUE_CAP, STORAGE_RETRY_BUDGET};
use crate::apps::{AttachError, AttachedApp, SystemApps};
use crate::domain::{AppSpec, ParticipantId, RecordingId};
use crate::server_event::ServerEvent;
use crate::sfu::tap::{
    room_tap, IngestMsg, RoomTap, RosterSnapshot, TapDrops, TapRegistry, TapSender, TAP_CAPACITY,
};
use crate::signaling::engine::SignalingState;
use crate::signaling::message::RecordingStopReason;

const STORAGE_FAILED: &str = "recording: storage failed, recording stopped";
const WORKER_STOPPED: &str = "recorder worker stopped";
const DEGRADED: &str = "recording: degraded, audio dropped";
const UNDECRYPTABLE: (u16, &str) = (424, "cannot decrypt audio from");
const DROPPED: (u16, &str) = (503, "degraded, no longer recording audio from");
const FINALIZE_FAILED: &str = "recording: finalisation failed, recording kept";

pub(crate) struct Context<S> {
    pub sink: Arc<S>,
    pub instance: Uuid,
    pub state: Arc<RwLock<SignalingState>>,
    pub apps: SystemApps,
    pub taps: TapRegistry,
    pub events: broadcast::Sender<ServerEvent>,
    pub spec: AppSpec,
    pub commands: mpsc::Sender<Command>,
}

pub(crate) enum Requester {
    Api(Reply<RecordingId>),
    Host(ParticipantId),
}

pub(crate) struct StopRequest {
    pub reason: RecordingStopReason,
    pub reply: Option<Reply<RecordingId>>,
}

pub(crate) struct Recording {
    pub room_id: String,
    pub id: RecordingId,
    pub requester: Requester,
    pub stop: oneshot::Receiver<StopRequest>,
}

struct Notice {
    kind: (u16, &'static str),
    participant: ParticipantId,
    display_name: Option<String>,
}

struct TapGuard(Arc<RoomTap>);

impl Drop for TapGuard {
    fn drop(&mut self) {
        self.0.clear();
    }
}

type Storage = JoinHandle<Result<Option<Manifest>, StorageFailure>>;

struct Live {
    attached: AttachedApp,
    tap: TapGuard,
    ingest: mpsc::Sender<IngestMsg>,
    finish: oneshot::Sender<Instant>,
    drops: Arc<TapDrops>,
    storage: Storage,
    notices: mpsc::UnboundedReceiver<Notice>,
    leftover: oneshot::Receiver<Manifest>,
}

enum Outcome {
    Stop(StopRequest),
    Fail(String),
}

pub(crate) async fn run<S: RecordingSink>(ctx: Arc<Context<S>>, recording: Recording) {
    let room_id = recording.room_id.clone();
    let id = recording.id;
    if let Err(error) = tokio::spawn(supervise(Arc::clone(&ctx), recording)).await {
        warn!(%id, %error, "recording supervisor ended abnormally");
        ctx.state
            .write()
            .await
            .unmark_recording(&room_id, id, RecordingStopReason::Failed);
        failed(&ctx, &room_id, id, error.to_string());
    }
    let _ = ctx.commands.send(Command::Ended { room_id, id }).await;
}

fn host_error(error: &RecordingError) -> (u16, String) {
    match error {
        RecordingError::AlreadyRecording(_) => (409, "recording: already recording".to_owned()),
        RecordingError::RoomNotFound(_) => (404, format!("recording: {error}")),
        _ => (500, format!("recording: {error}")),
    }
}

impl Requester {
    async fn answer(
        self,
        state: &RwLock<SignalingState>,
        result: Result<RecordingId, RecordingError>,
    ) {
        match (self, result) {
            (Requester::Api(reply), result) => {
                let _ = reply.send(result);
            }
            (Requester::Host(_), Ok(_)) => {}
            (Requester::Host(by), Err(error)) => {
                let (code, message) = host_error(&error);
                state.read().await.send_error_to(&by, code, &message);
            }
        }
    }
}

fn worker_name(id: RecordingId) -> String {
    let id = id.to_string();
    let short = id.split('-').next().unwrap_or(&id);
    format!("seameet-rec-{short}")
}

fn notice_message(notice: &Notice) -> String {
    let (_, what) = notice.kind;
    let pid = notice.participant;
    match &notice.display_name {
        Some(name) => format!("recording: {what} {name} ({pid})"),
        None => format!("recording: {what} {pid}"),
    }
}

async fn supervise<S: RecordingSink>(ctx: Arc<Context<S>>, recording: Recording) {
    let ctx = &*ctx;
    let Recording {
        room_id,
        id,
        requester,
        mut stop,
    } = recording;
    let mut live = match begin(ctx, &room_id, id).await {
        Ok(live) => live,
        Err(error) => {
            requester.answer(&ctx.state, Err(error)).await;
            return;
        }
    };
    requester.answer(&ctx.state, Ok(id)).await;
    let _ = ctx.events.send(ServerEvent::RecordingStarted {
        recording_id: id,
        room_id: room_id.clone(),
        manifest_key: manifest_key(id),
    });

    let mut tick = interval_at(Instant::now() + ROSTER_TICK, ROSTER_TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let outcome = loop {
        tokio::select! {
            _ = tick.tick() => {
                let state = ctx.state.read().await;
                match state.room(&room_id) {
                    Some(room) if live.attached.is_attached() => {
                        let roster = IngestMsg::Roster(RosterSnapshot {
                            at: Instant::now(),
                            participants: room.participants_snapshot(),
                        });
                        if live.ingest.try_send(roster).is_err() {
                            live.drops.degrade();
                        }
                    }
                    _ => break Outcome::Stop(StopRequest {
                        reason: RecordingStopReason::RoomClosed,
                        reply: None,
                    }),
                }
            }
            request = &mut stop => break Outcome::Stop(request.unwrap_or(StopRequest {
                reason: RecordingStopReason::Stopped,
                reply: None,
            })),
            Some(notice) = live.notices.recv() => {
                let message = notice_message(&notice);
                ctx.state.read().await.notify_hosts(&room_id, notice.kind.0, &message);
            }
            () = live.drops.degraded() => {
                warn!(%id, room = room_id, "recording degraded, audio dropped");
                ctx.state.read().await.notify_hosts(&room_id, 503, DEGRADED);
            }
            result = &mut live.storage => break Outcome::Fail(match result {
                Ok(Ok(_)) => WORKER_STOPPED.to_owned(),
                Ok(Err(failure)) => failure.reason,
                Err(join) => join.to_string(),
            }),
        }
    };

    let Live {
        attached,
        tap,
        ingest,
        finish,
        storage,
        leftover,
        ..
    } = live;
    drop(tap);
    drop(stop);
    let _ = finish.send(Instant::now());
    drop(ingest);

    match outcome {
        Outcome::Stop(StopRequest { reason, reply }) => {
            release(ctx, &room_id, id, reason, attached).await;
            released(ctx, &room_id, id).await;
            if let Some(reply) = reply {
                let _ = reply.send(Ok(id));
            }
            let (failure, found) = match storage.await {
                Ok(Ok(Some(mut manifest))) => {
                    manifest.stop_reason = Some(reason);
                    match finalize(&*ctx.sink, ctx.instance, manifest.clone(), false).await {
                        Ok(_) => {
                            let _ = ctx.events.send(ServerEvent::RecordingFinished {
                                recording_id: id,
                                room_id: room_id.clone(),
                                manifest_key: manifest_key(id),
                            });
                            return;
                        }
                        Err(error) => {
                            warn!(%id, %error, "recording could not be finalised");
                            ctx.state
                                .read()
                                .await
                                .notify_hosts(&room_id, 500, FINALIZE_FAILED);
                            let key = manifest_key(id);
                            let failure = format!("finalise {key}: {}", error.redacted());
                            put_failed(&*ctx.sink, id, Some(manifest), reason, &failure).await;
                            failed(ctx, &room_id, id, failure);
                            return;
                        }
                    }
                }
                Ok(Ok(None)) => (WORKER_STOPPED.to_owned(), None),
                Ok(Err(failure)) => (failure.reason, failure.manifest),
                Err(join) => (join.to_string(), None),
            };
            ctx.state
                .read()
                .await
                .notify_hosts(&room_id, 507, STORAGE_FAILED);
            let manifest = failed_manifest(found, leftover).await;
            put_failed(&*ctx.sink, id, manifest, reason, &failure).await;
            failed(ctx, &room_id, id, failure);
        }
        Outcome::Fail(failure) => {
            let reason = RecordingStopReason::Failed;
            release(ctx, &room_id, id, reason, attached).await;
            released(ctx, &room_id, id).await;
            ctx.state
                .read()
                .await
                .notify_hosts(&room_id, 507, STORAGE_FAILED);
            let manifest = leftover.await.ok();
            put_failed(&*ctx.sink, id, manifest, reason, &failure).await;
            failed(ctx, &room_id, id, failure);
        }
    }
}

async fn begin<S: RecordingSink>(
    ctx: &Context<S>,
    room_id: &str,
    id: RecordingId,
) -> Result<Live, RecordingError> {
    let mut attached =
        ctx.apps
            .attach(room_id, ctx.spec.clone())
            .await
            .map_err(|error| match error {
                AttachError::RoomNotFound(room) => RecordingError::RoomNotFound(room),
                AttachError::IdTaken => RecordingError::Stopped,
            })?;
    let Some(decryptor) = attached.take_decryptor() else {
        attached.detach().await;
        return Err(RecordingError::Stopped);
    };
    let started = Instant::now();
    let started_utc = SystemTime::now();
    let marked = {
        let mut state = ctx.state.write().await;
        let e2ee_required = state.e2ee_required();
        state.mark_recording(room_id, id, started).then(|| {
            (
                e2ee_required,
                state.room(room_id).map(|r| r.participants_snapshot()),
            )
        })
    };
    let Some((e2ee_required, Some(participants))) = marked else {
        attached.detach().await;
        return Err(RecordingError::RoomNotFound(room_id.to_owned()));
    };

    let drops = Arc::new(TapDrops::default());
    let shed = Arc::new(ShedTracks::default());
    let ingest = Ingest::new(
        decryptor,
        RecordingMeta {
            id,
            instance: ctx.instance,
            room_id: room_id.to_owned(),
            started,
            started_utc,
            recorder: RecorderInfo {
                app_id: attached.id(),
                fingerprint: ctx.apps.fingerprint().to_string(),
            },
            e2ee_required,
            drops: Arc::clone(&drops),
            shed: Arc::clone(&shed),
        },
    );
    let initial = ingest.manifest_json();
    let (ingest_tx, ingest_rx) = mpsc::channel(TAP_CAPACITY);
    let (jobs, jobs_rx) = mpsc::channel(STORAGE_QUEUE_CAP);
    let (notices_tx, notices) = mpsc::unbounded_channel();
    let (leftover_tx, leftover) = oneshot::channel();
    let (finish, finish_rx) = oneshot::channel();
    let worker_jobs = jobs.clone();
    let spawned = std::thread::Builder::new()
        .name(worker_name(id))
        .spawn(move || {
            work(
                ingest,
                ingest_rx,
                finish_rx,
                worker_jobs,
                notices_tx,
                leftover_tx,
            )
        });
    if let Err(error) = spawned {
        warn!(%id, %error, "recorder worker could not start");
        release(ctx, room_id, id, RecordingStopReason::Failed, attached).await;
        return Err(RecordingError::Stopped);
    }
    let storage = tokio::spawn(run_storage(
        Arc::clone(&ctx.sink),
        manifest_key(id),
        jobs_rx,
        shed,
    ));
    let _ = jobs.send(StorageJob::Manifest(initial)).await;
    drop(jobs);
    let _ = ingest_tx
        .send(IngestMsg::Roster(RosterSnapshot {
            at: started,
            participants,
        }))
        .await;

    let room_tap = room_tap(&ctx.taps, room_id);
    if !room_tap.install(TapSender::new(
        ingest_tx.clone(),
        Arc::clone(&drops),
        room_id,
    )) {
        warn!(%id, room = room_id, "recording tap already in use");
        release(ctx, room_id, id, RecordingStopReason::Failed, attached).await;
        return Err(RecordingError::AlreadyRecording(room_id.to_owned()));
    }
    Ok(Live {
        attached,
        tap: TapGuard(room_tap),
        ingest: ingest_tx,
        finish,
        drops,
        storage,
        notices,
        leftover,
    })
}

async fn release<S: RecordingSink>(
    ctx: &Context<S>,
    room_id: &str,
    id: RecordingId,
    reason: RecordingStopReason,
    attached: AttachedApp,
) {
    ctx.state
        .write()
        .await
        .unmark_recording(room_id, id, reason);
    attached.detach().await;
}

async fn released<S>(ctx: &Context<S>, room_id: &str, id: RecordingId) {
    let room_id = room_id.to_owned();
    let _ = ctx.commands.send(Command::Released { room_id, id }).await;
}

async fn failed_manifest(
    found: Option<Box<Manifest>>,
    leftover: oneshot::Receiver<Manifest>,
) -> Option<Manifest> {
    match found {
        Some(manifest) => Some(*manifest),
        None => leftover.await.ok(),
    }
}

async fn put_failed<S: RecordingSink>(
    sink: &S,
    id: RecordingId,
    manifest: Option<Manifest>,
    reason: RecordingStopReason,
    failure: &str,
) {
    let Some(mut manifest) = manifest else {
        return;
    };
    manifest.status = ManifestStatus::Failed;
    manifest.lease = None;
    manifest.stop_reason = Some(reason);
    manifest.failure = Some(failure.to_owned());
    let key: ObjectKey = manifest_key(id);
    let Ok(json) = serde_json::to_vec(&manifest) else {
        return;
    };
    if let Err(error) = put_with_retry(sink, &key, Bytes::from(json), STORAGE_RETRY_BUDGET).await {
        warn!(%key, %error, "failed recording manifest could not be stored");
    }
}

fn failed<S>(ctx: &Context<S>, room_id: &str, id: RecordingId, reason: String) {
    let _ = ctx.events.send(ServerEvent::RecordingFailed {
        recording_id: id,
        room_id: room_id.to_owned(),
        reason,
        manifest_key: manifest_key(id),
    });
}

fn work<D: Decrypt>(
    mut ingest: Ingest<D>,
    mut rx: mpsc::Receiver<IngestMsg>,
    mut finish: oneshot::Receiver<Instant>,
    jobs: mpsc::Sender<StorageJob>,
    notices: mpsc::UnboundedSender<Notice>,
    leftover: oneshot::Sender<Manifest>,
) {
    let mut out = Vec::new();
    while let Some(msg) = rx.blocking_recv() {
        match msg {
            IngestMsg::Packet(packet) => ingest.on_packet(packet, &mut out),
            IngestMsg::Roster(roster) => ingest.on_roster(roster, &mut out),
        }
        forward(&mut out, &jobs, &notices);
    }
    let Ok(at) = finish.try_recv() else {
        return;
    };
    let manifest = ingest.finish(at, &mut out);
    forward(&mut out, &jobs, &notices);
    let finish = StorageJob::Finish(Box::new(manifest));
    if let Err(SendError(StorageJob::Finish(manifest))) = jobs.blocking_send(finish) {
        let _ = leftover.send(*manifest);
    }
}

fn forward(
    out: &mut Vec<IngestOutput>,
    jobs: &mpsc::Sender<StorageJob>,
    notices: &mpsc::UnboundedSender<Notice>,
) {
    for output in out.drain(..) {
        let (kind, participant, display_name) = match output {
            IngestOutput::Chunk { track, key, bytes } => {
                let _ = jobs.blocking_send(StorageJob::Chunk { track, key, bytes });
                continue;
            }
            IngestOutput::Manifest(manifest) => {
                let _ = jobs.blocking_send(StorageJob::Manifest(manifest));
                continue;
            }
            IngestOutput::Undecryptable {
                participant,
                display_name,
            } => (UNDECRYPTABLE, participant, display_name),
            IngestOutput::Dropped {
                participant,
                display_name,
            } => (DROPPED, participant, display_name),
        };
        let _ = notices.send(Notice {
            kind,
            participant,
            display_name,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::sleep;

    use super::*;
    use crate::apps::FrameError;
    use crate::recording::testing::{recording_manifest, MemorySink};
    use crate::signaling::message::ParticipantStatus;

    struct Plain;

    impl Decrypt for Plain {
        fn decrypt(&mut self, _: ParticipantId, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
            Ok(frame.to_vec())
        }
    }

    #[test]
    fn stop_with_a_full_ingest_queue_still_finishes() {
        let started = Instant::now();
        let ingest = Ingest::new(
            Plain,
            RecordingMeta {
                id: RecordingId::random(),
                instance: Uuid::nil(),
                room_id: "r".into(),
                started,
                started_utc: SystemTime::UNIX_EPOCH,
                recorder: recording_manifest(RecordingId::random()).recorder,
                e2ee_required: false,
                drops: Arc::new(TapDrops::default()),
                shed: Arc::new(ShedTracks::default()),
            },
        );
        let (tx, rx) = mpsc::channel(1);
        let who = ParticipantId::new(uuid::Uuid::from_u128(7));
        let roster = IngestMsg::Roster(RosterSnapshot {
            at: started,
            participants: vec![ParticipantStatus {
                id: who,
                display_name: None,
                audio_muted: false,
                video_muted: false,
                screen_sharing: false,
                e2ee: false,
                role: Default::default(),
            }],
        });
        tx.try_send(roster).unwrap();
        assert!(tx
            .try_send(IngestMsg::Roster(RosterSnapshot {
                at: started,
                participants: Vec::new(),
            }))
            .is_err());
        let (finish, finish_rx) = oneshot::channel();
        finish.send(started + Duration::from_secs(2)).unwrap();
        drop(tx);
        let (jobs, mut jobs_rx) = mpsc::channel(4);
        let (notices, _notices_rx) = mpsc::unbounded_channel();
        let (leftover, _leftover_rx) = oneshot::channel();
        work(ingest, rx, finish_rx, jobs, notices, leftover);
        let Ok(StorageJob::Finish(manifest)) = jobs_rx.try_recv() else {
            panic!("no finish job");
        };
        assert_eq!(manifest.duration_ms, 2_000);
        assert_eq!(manifest.tracks.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_manifest_is_stored_once_the_sink_recovers() {
        let sink = MemorySink::failing_after(0);
        let id = RecordingId::random();
        let manifest = Some(recording_manifest(id));
        let put = put_failed(&sink, id, manifest, RecordingStopReason::Stopped, "down");
        let heal = async {
            sleep(Duration::from_secs(10)).await;
            sink.heal();
        };
        tokio::join!(put, heal);
        let stored = sink.object(manifest_key(id).as_str()).unwrap();
        let stored: Manifest = serde_json::from_slice(&stored).unwrap();
        assert_eq!(stored.status, ManifestStatus::Failed);
        assert_eq!(stored.failure.as_deref(), Some("down"));
    }

    #[tokio::test]
    async fn a_finish_held_by_storage_wins_over_the_leftover() {
        let (_tx, leftover) = oneshot::channel();
        let manifest = recording_manifest(RecordingId::random());
        let found = failed_manifest(Some(Box::new(manifest.clone())), leftover).await;
        assert_eq!(found, Some(manifest));
    }

    #[test]
    fn notices_name_the_participant() {
        let participant = ParticipantId::new(uuid::Uuid::from_u128(7));
        let mut notice = Notice {
            kind: DROPPED,
            participant,
            display_name: Some("Awen".into()),
        };
        assert_eq!(
            notice_message(&notice),
            format!("recording: degraded, no longer recording audio from Awen ({participant})")
        );
        notice.kind = UNDECRYPTABLE;
        notice.display_name = None;
        assert_eq!(
            notice_message(&notice),
            format!("recording: cannot decrypt audio from {participant}")
        );
    }

    #[test]
    fn host_errors_map_to_status_codes() {
        let room = || "r".to_owned();
        assert_eq!(
            host_error(&RecordingError::AlreadyRecording(room())),
            (409, "recording: already recording".to_owned())
        );
        assert_eq!(
            host_error(&RecordingError::RoomNotFound(room())),
            (404, "recording: room r has no participant".to_owned())
        );
        assert_eq!(
            host_error(&RecordingError::Stopped),
            (500, "recording: the recorder has stopped".to_owned())
        );
    }
}
