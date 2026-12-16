//! Finalisation of recordings whose recorder died before stopping them.

use std::time::{Duration, SystemTime};

use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::controller::{list, Command};
use super::finalize::{parse_rfc3339_millis, FinalizeError};
use super::ingest::MANIFEST_HEARTBEAT;
use super::key::manifest_key;
use super::manifest::{Manifest, ManifestStatus};
use super::sink::{RecordingSink, SinkError};
use super::RecordingError;

/// A live recorder rewrites its manifest every [`MANIFEST_HEARTBEAT`]; one
/// that has not for this long is taken for dead.
pub(crate) const RECOVERY_QUIET: Duration = Duration::from_secs(4 * MANIFEST_HEARTBEAT.as_secs());

#[derive(Default)]
pub(crate) struct Pass {
    pub finalised: Vec<Manifest>,
    /// Unfinished recordings written too recently to tell a dead recorder
    /// from one that is live in another process.
    pub recent: Vec<Manifest>,
}

fn written_recently(manifest: &Manifest, now: SystemTime) -> bool {
    let Some(started) = parse_rfc3339_millis(&manifest.started_at) else {
        return false;
    };
    let written = started + Duration::from_millis(manifest.duration_ms);
    match now.duration_since(written) {
        Ok(age) => age < RECOVERY_QUIET,
        Err(_) => true,
    }
}

fn leased_elsewhere(manifest: &Manifest, instance: Uuid, now: SystemTime) -> bool {
    manifest
        .lease
        .as_ref()
        .is_some_and(|lease| lease.blocks(instance, now))
}

async fn finalise(commands: &mpsc::Sender<Command>, manifest: &Manifest) -> Option<Manifest> {
    let id = manifest.recording_id;
    let (reply, answer) = oneshot::channel();
    let key = manifest_key(id);
    commands.send(Command::Finalize { key, reply }).await.ok()?;
    match answer.await.ok()? {
        Ok(manifest) => {
            info!(%id, room = manifest.room_id, "interrupted recording finalised");
            Some(manifest)
        }
        Err(
            error @ (RecordingError::AlreadyRecording(_)
            | RecordingError::Busy(_)
            | RecordingError::Finalize(FinalizeError::Leased(_))
            | RecordingError::Stopped),
        ) => {
            debug!(%id, %error, "interrupted recording left alone");
            None
        }
        Err(error) => {
            warn!(%id, %error, "interrupted recording could not be finalised");
            None
        }
    }
}

/// Finalises every recording left in `recording` state whose manifest is
/// older than [`RECOVERY_QUIET`]. A recording that is live in this process
/// is refused by the controller; one leased by another live process is left
/// alone.
pub(crate) async fn pass<S: RecordingSink>(
    sink: &S,
    instance: Uuid,
    commands: &mpsc::Sender<Command>,
    now: SystemTime,
) -> Result<Pass, SinkError> {
    let mut pass = Pass::default();
    for manifest in list(sink).await? {
        if manifest.status != ManifestStatus::Recording {
            continue;
        }
        if leased_elsewhere(&manifest, instance, now) || written_recently(&manifest, now) {
            pass.recent.push(manifest);
        } else {
            pass.finalised.extend(finalise(commands, &manifest).await);
        }
    }
    Ok(pass)
}

/// Second look at the recordings a pass found too recent, one
/// [`RECOVERY_QUIET`] later: a manifest that has not changed has no recorder.
pub(crate) async fn recheck<S: RecordingSink>(
    sink: &S,
    commands: &mpsc::Sender<Command>,
    recent: Vec<Manifest>,
) -> Vec<Manifest> {
    let mut finalised = Vec::new();
    for seen in recent {
        let key = manifest_key(seen.recording_id);
        let unchanged = match sink.get(&key).await {
            Ok(stored) => serde_json::from_slice::<Manifest>(&stored).is_ok_and(|now| now == seen),
            Err(error) => {
                debug!(%key, %error, "recording manifest could not be read again");
                false
            }
        };
        if unchanged {
            finalised.extend(finalise(commands, &seen).await);
        }
    }
    finalised
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::domain::RecordingId;
    use crate::recording::manifest::rfc3339_millis;
    use crate::recording::testing::recording_manifest;

    #[test]
    fn a_manifest_is_recent_for_four_heartbeats_after_its_last_write() {
        let started = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut manifest = recording_manifest(RecordingId::random());
        manifest.started_at = rfc3339_millis(started);
        manifest.duration_ms = 60_000;
        let written = started + Duration::from_secs(60);
        assert!(written_recently(&manifest, written));
        assert!(written_recently(
            &manifest,
            written - Duration::from_secs(5)
        ));
        assert!(written_recently(
            &manifest,
            written + RECOVERY_QUIET - Duration::from_millis(1)
        ));
        assert!(!written_recently(&manifest, written + RECOVERY_QUIET));
        manifest.started_at = "garbage".into();
        assert!(!written_recently(&manifest, written));
    }
}
