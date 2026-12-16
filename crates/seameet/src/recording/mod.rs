//! Per-speaker room recording.

mod controller;
mod finalize;
mod fs;
mod ingest;
mod key;
mod manifest;
mod opus;
mod recovery;
#[cfg(feature = "recording-s3")]
mod s3;
mod sink;
mod storage;
mod supervisor;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot, RwLock};
use tokio::time::sleep;
use tracing::{error, warn};
use uuid::Uuid;

pub use finalize::FinalizeError;
pub use fs::{FsSink, FsWriter};
pub use key::ObjectKey;
pub use manifest::{
    Chunk, Event, EventKind, Gap, Lease, Manifest, ManifestStatus, Presence, RecorderInfo, Segment,
    Track, TrackStatus,
};
#[cfg(feature = "recording-s3")]
pub use s3::{S3Sink, S3SinkConfig, S3Writer};
pub use sink::{RecordingSink, SinkError, SinkWriter};

use crate::apps::SystemApps;
use crate::domain::{AppSpec, RecordingId};
use crate::server_event::ServerEvent;
use crate::sfu::tap::TapRegistry;
use crate::signaling::engine::SignalingState;
use crate::signaling::recording::RECORDING_REQUEST_CAP;
use controller::{Command, Reply};
use recovery::RECOVERY_QUIET;
use supervisor::Context;

pub(crate) const RECORDER_APP_NAME: &str = "Recorder";
pub(crate) const RECORDER_APP_PURPOSE: &str = "Records one audio track per participant";
pub(crate) const ROSTER_TICK: Duration = Duration::from_millis(250);
pub(crate) const COMMAND_CAP: usize = 64;
pub(crate) const STORAGE_QUEUE_CAP: usize = 16;
pub(crate) const STORAGE_RETRY_BUDGET: Duration = Duration::from_secs(300);
pub(crate) const STORAGE_BUFFER_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const STORAGE_TRACK_BYTES: usize = STORAGE_BUFFER_BYTES / 4;

/// Failure of a recording request.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RecordingError {
    /// The server was built without a recording sink.
    #[error("no recording sink configured")]
    NoSink,
    /// The room does not exist.
    #[error("room {0} has no participant")]
    RoomNotFound(String),
    /// The room is already being recorded.
    #[error("room {0} is already being recorded")]
    AlreadyRecording(String),
    /// The room is not being recorded.
    #[error("room {0} is not being recorded")]
    NotRecording(String),
    /// Another finalisation or deletion of the recording at this manifest key
    /// is running.
    #[error("recording {0} is already being finalised or deleted")]
    Busy(ObjectKey),
    /// Storage failure.
    #[error(transparent)]
    Sink(#[from] SinkError),
    /// Finalisation failure.
    #[error(transparent)]
    Finalize(#[from] FinalizeError),
    /// The recorder is no longer running.
    #[error("the recorder has stopped")]
    Stopped,
}

/// Starts and stops room recordings. Cheap to clone.
#[derive(Clone)]
pub struct Recordings {
    commands: Option<mpsc::Sender<Command>>,
    #[cfg(test)]
    pub(crate) taps: TapRegistry,
}

impl Recordings {
    pub(crate) fn disabled() -> Self {
        Self {
            commands: None,
            #[cfg(test)]
            taps: TapRegistry::default(),
        }
    }

    /// Starts recording `room_id`, which must have at least one participant.
    pub async fn start(&self, room_id: &str) -> Result<RecordingId, RecordingError> {
        self.request(|reply| Command::Start {
            room_id: room_id.to_owned(),
            reply,
        })
        .await
    }

    /// Stops recording `room_id`. Returns once capture stopped; finalisation
    /// reports through `RecordingFinished` or `RecordingFailed`.
    pub async fn stop(&self, room_id: &str) -> Result<RecordingId, RecordingError> {
        self.request(|reply| Command::Stop {
            room_id: room_id.to_owned(),
            reply,
        })
        .await
    }

    /// Finalises the recording whose manifest is at `manifest_key`, for example
    /// one interrupted by a crash. Chunks uploaded after the last manifest
    /// write are folded in. A finished recording is returned as is. A call
    /// while another finalisation of the same key runs returns
    /// [`RecordingError::Busy`].
    pub async fn finalize(&self, manifest_key: &str) -> Result<Manifest, RecordingError> {
        let key = ObjectKey::new(manifest_key)?;
        self.request(|reply| Command::Finalize { key, reply }).await
    }

    /// Lists the manifests of the recordings in the store.
    pub async fn list(&self) -> Result<Vec<Manifest>, RecordingError> {
        self.request(|reply| Command::List { reply }).await
    }

    /// Deletes the recording with the given id from the store.
    pub async fn delete(&self, id: RecordingId) -> Result<(), RecordingError> {
        self.request(|reply| Command::Delete { id, reply }).await
    }

    /// Finalises the recordings an earlier process left unfinished and
    /// returns their manifests. [`SeaMeetServer::run`] does it at start.
    ///
    /// A recording that is live in this server is never touched. One whose
    /// manifest was written in the last two minutes is left alone too, as its
    /// recorder may be live in another process that shares the sink: call
    /// again later, or finalise it by key.
    ///
    /// [`SeaMeetServer::run`]: crate::SeaMeetServer::run
    pub async fn recover(&self) -> Result<Vec<Manifest>, RecordingError> {
        let pass = self.request(|reply| Command::Recover { reply }).await?;
        Ok(pass.finalised)
    }

    /// Runs [`Self::recover`] in the background, then looks once more at the
    /// recordings that were too recent to judge.
    pub(crate) fn recover_at_startup(&self) {
        let Some(commands) = self.commands.clone() else {
            return;
        };
        let recordings = self.clone();
        tokio::spawn(async move {
            let recent = match recordings.request(|reply| Command::Recover { reply }).await {
                Ok(pass) => pass.recent,
                Err(RecordingError::Stopped) => return,
                Err(error) => {
                    warn!(%error, "interrupted recordings could not be looked up");
                    return;
                }
            };
            if recent.is_empty() {
                return;
            }
            tokio::select! {
                () = sleep(RECOVERY_QUIET) => {}
                () = commands.closed() => return,
            }
            let _ = recordings
                .request(|reply| Command::Recheck { recent, reply })
                .await;
        });
    }

    pub(crate) async fn shutdown(&self) {
        let Some(commands) = self.commands.as_ref() else {
            return;
        };
        let (done, drained) = oneshot::channel();
        if commands.send(Command::Shutdown { done }).await.is_ok() {
            let _ = drained.await;
        }
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, RecordingError> {
        let commands = self.commands.as_ref().ok_or(RecordingError::NoSink)?;
        let (reply, answer) = oneshot::channel();
        commands
            .send(command(reply))
            .await
            .map_err(|_| RecordingError::Stopped)?;
        answer.await.map_err(|_| RecordingError::Stopped)?
    }
}

pub(crate) struct RecorderDeps {
    pub state: Arc<RwLock<SignalingState>>,
    pub apps: SystemApps,
    pub taps: TapRegistry,
    pub events: broadcast::Sender<ServerEvent>,
}

pub(crate) type RecorderFactory = Box<dyn FnOnce(RecorderDeps) -> Recordings + Send>;

pub(crate) fn spawn<S: RecordingSink>(sink: S, deps: RecorderDeps) -> Recordings {
    let spec = match AppSpec::new(RECORDER_APP_NAME, RECORDER_APP_PURPOSE) {
        Ok(spec) => spec,
        Err(e) => {
            error!(error = %e, "recorder app spec rejected, recording disabled");
            return Recordings::disabled();
        }
    };
    let (requests_tx, requests) = mpsc::channel(RECORDING_REQUEST_CAP);
    let pending = match deps.state.try_write() {
        Ok(mut state) => {
            state.set_recording_requests(requests_tx);
            None
        }
        Err(_) => Some(requests_tx),
    };
    let (commands_tx, commands) = mpsc::channel(COMMAND_CAP);
    let recordings = Recordings {
        commands: Some(commands_tx.clone()),
        #[cfg(test)]
        taps: Arc::clone(&deps.taps),
    };
    let ctx = Arc::new(Context {
        sink: Arc::new(sink),
        instance: Uuid::new_v4(),
        state: deps.state,
        apps: deps.apps,
        taps: deps.taps,
        events: deps.events,
        spec,
        commands: commands_tx,
    });
    tokio::spawn(controller::run(ctx, commands, requests, pending));
    recordings
}
