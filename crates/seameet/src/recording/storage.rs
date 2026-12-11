use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError, RwLock};

use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::warn;

use super::key::ObjectKey;
use super::manifest::Manifest;
use super::sink::{put_with_retry, redact, RecordingSink};
use super::{STORAGE_BUFFER_BYTES, STORAGE_RETRY_BUDGET, STORAGE_TRACK_BYTES};
use crate::domain::ParticipantId;

pub(crate) enum StorageJob {
    Manifest(Bytes),
    Chunk {
        track: ParticipantId,
        key: ObjectKey,
        bytes: Bytes,
    },
    Finish(Box<Manifest>),
}

#[derive(Debug)]
pub(crate) struct StorageFailure {
    pub reason: String,
    pub manifest: Option<Box<Manifest>>,
}

impl StorageJob {
    fn len(&self) -> usize {
        match self {
            StorageJob::Manifest(manifest) => manifest.len(),
            StorageJob::Chunk { bytes, .. } => bytes.len(),
            StorageJob::Finish(_) => 0,
        }
    }
}

/// Tracks whose chunks are no longer stored because they held more than
/// their share of the storage buffer.
#[derive(Default)]
pub(crate) struct ShedTracks(RwLock<HashSet<ParticipantId>>);

impl ShedTracks {
    pub(crate) fn contains(&self, track: ParticipantId) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&track)
    }

    pub(crate) fn insert(&self, track: ParticipantId) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(track);
    }
}

struct Buffer<'a> {
    jobs: VecDeque<StorageJob>,
    bytes: usize,
    by_track: HashMap<ParticipantId, usize>,
    shed: &'a ShedTracks,
}

impl<'a> Buffer<'a> {
    fn new(shed: &'a ShedTracks) -> Self {
        Self {
            jobs: VecDeque::new(),
            bytes: 0,
            by_track: HashMap::new(),
            shed,
        }
    }

    fn pop(&mut self) -> Option<StorageJob> {
        let job = self.jobs.pop_front()?;
        self.bytes -= job.len();
        if let StorageJob::Chunk { track, bytes, .. } = &job {
            if let Some(held) = self.by_track.get_mut(track) {
                *held -= bytes.len();
            }
        }
        Some(job)
    }

    fn push(&mut self, job: StorageJob) -> Result<(), String> {
        if let StorageJob::Chunk { track, bytes, .. } = &job {
            if self.shed.contains(*track) {
                return Ok(());
            }
            let held = self.by_track.entry(*track).or_default();
            if *held + bytes.len() > STORAGE_TRACK_BYTES {
                let track = *track;
                self.shed(track);
                return Ok(());
            }
            *held += bytes.len();
        }
        self.bytes += job.len();
        self.jobs.push_back(job);
        if self.bytes > STORAGE_BUFFER_BYTES {
            return Err("storage buffer full".to_owned());
        }
        Ok(())
    }

    fn shed(&mut self, track: ParticipantId) {
        let held = self.by_track.remove(&track).unwrap_or(0);
        warn!(
            participant = %track,
            held,
            "track holds too much of the recording storage buffer, its audio is no longer stored"
        );
        self.shed.insert(track);
        self.jobs
            .retain(|job| !matches!(job, StorageJob::Chunk { track: of, .. } if *of == track));
        self.bytes -= held;
    }
}

async fn put<S: RecordingSink>(sink: &S, key: &ObjectKey, body: Bytes) -> Result<(), String> {
    put_with_retry(sink, key, body, STORAGE_RETRY_BUDGET)
        .await
        .map_err(|error| {
            warn!(%key, %error, "recording storage put failed");
            format!("put {key}: {}", redact(&error))
        })
}

async fn store<S: RecordingSink>(
    sink: &S,
    manifest_key: &ObjectKey,
    job: StorageJob,
) -> Result<Option<Manifest>, String> {
    match job {
        StorageJob::Manifest(manifest) => put(sink, manifest_key, manifest).await?,
        StorageJob::Chunk { key, bytes, .. } => put(sink, &key, bytes).await?,
        StorageJob::Finish(manifest) => return Ok(Some(*manifest)),
    }
    Ok(None)
}

async fn drive<S: RecordingSink>(
    sink: &S,
    manifest_key: &ObjectKey,
    jobs: &mut mpsc::Receiver<StorageJob>,
    pending: &mut Buffer<'_>,
) -> Result<Option<Manifest>, String> {
    loop {
        let job = match pending.pop() {
            Some(job) => job,
            None => match jobs.recv().await {
                Some(job) => job,
                None => return Ok(None),
            },
        };
        let stored = store(sink, manifest_key, job);
        tokio::pin!(stored);
        let stored = loop {
            tokio::select! {
                biased;
                stored = &mut stored => break stored,
                Some(next) = jobs.recv() => pending.push(next)?,
            }
        };
        if let Some(manifest) = stored? {
            return Ok(Some(manifest));
        }
    }
}

pub(crate) async fn run_storage<S: RecordingSink>(
    sink: Arc<S>,
    manifest_key: ObjectKey,
    mut jobs: mpsc::Receiver<StorageJob>,
    shed: Arc<ShedTracks>,
) -> Result<Option<Manifest>, StorageFailure> {
    let mut pending = Buffer::new(&shed);
    let reason = match drive(&*sink, &manifest_key, &mut jobs, &mut pending).await {
        Ok(stored) => return Ok(stored),
        Err(reason) => reason,
    };
    jobs.close();
    let manifest = pending
        .jobs
        .into_iter()
        .chain(std::iter::from_fn(|| jobs.try_recv().ok()))
        .find_map(|job| match job {
            StorageJob::Finish(manifest) => Some(manifest),
            _ => None,
        });
    Err(StorageFailure { reason, manifest })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::{sleep, Instant};

    use super::*;
    use crate::domain::RecordingId;
    use crate::recording::testing::{recording_manifest, MemorySink};

    fn key(s: &str) -> ObjectKey {
        ObjectKey::new(s).unwrap()
    }

    fn track(n: u128) -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(n))
    }

    fn storage(
        sink: &Arc<MemorySink>,
        rx: mpsc::Receiver<StorageJob>,
    ) -> impl std::future::Future<Output = Result<Option<Manifest>, StorageFailure>> {
        run_storage(
            Arc::clone(sink),
            key("r/manifest.json"),
            rx,
            Arc::new(ShedTracks::default()),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn chunk_is_written_before_its_manifest() {
        let sink = Arc::new(MemorySink::default());
        let (tx, rx) = mpsc::channel(4);
        tx.send(StorageJob::Chunk {
            track: track(0),
            key: key("r/parts/p-0/00000.opus"),
            bytes: Bytes::from_static(b"chunk"),
        })
        .await
        .unwrap();
        tx.send(StorageJob::Manifest(Bytes::from_static(b"manifest")))
            .await
            .unwrap();
        drop(tx);
        let result = storage(&sink, rx).await;
        assert!(matches!(result, Ok(None)));
        assert_eq!(
            sink.ops(),
            vec![
                "put r/parts/p-0/00000.opus".to_owned(),
                "put r/manifest.json".to_owned()
            ]
        );
        assert_eq!(
            sink.object("r/manifest.json"),
            Some(Bytes::from_static(b"manifest"))
        );
    }

    fn chunk(i: usize, len: usize) -> StorageJob {
        chunk_of(i % 8, i, len)
    }

    fn chunk_of(of: usize, i: usize, len: usize) -> StorageJob {
        StorageJob::Chunk {
            track: track(of as u128),
            key: key(&format!("r/parts/p{of}-0/{i:05}.opus")),
            bytes: Bytes::from(vec![0; len]),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_three_second_outage_loses_no_chunk() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(storage(&sink, rx));
        for i in 0..8 {
            tx.send(chunk(i, 16)).await.unwrap();
        }
        tx.send(StorageJob::Manifest(Bytes::from_static(b"manifest")))
            .await
            .unwrap();
        sleep(Duration::from_secs(3)).await;
        sink.heal();
        drop(tx);
        assert!(matches!(storage.await.unwrap(), Ok(None)));
        for i in 0..8 {
            assert!(sink
                .object(&format!("r/parts/p{i}-0/{i:05}.opus"))
                .is_some());
        }
        assert!(sink.object("r/manifest.json").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_past_the_budget_fails_the_storage() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        tx.send(StorageJob::Manifest(Bytes::from_static(b"m")))
            .await
            .unwrap();
        let start = Instant::now();
        let failure = storage(&sink, rx).await.unwrap_err();
        assert_eq!(failure.reason, "put r/manifest.json: storage backend error");
        assert!(start.elapsed() > STORAGE_RETRY_BUDGET - Duration::from_secs(30));
        assert!(start.elapsed() <= STORAGE_RETRY_BUDGET);
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_buffer_fails_the_storage() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(storage(&sink, rx));
        let start = Instant::now();
        let mb = 1 << 20;
        for i in 0..STORAGE_BUFFER_BYTES / mb + 2 {
            if tx.send(chunk(i, mb)).await.is_err() {
                break;
            }
        }
        let failure = storage.await.unwrap().unwrap_err();
        assert_eq!(failure.reason, "storage buffer full");
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_queued_behind_a_failed_write_is_handed_back() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(storage(&sink, rx));
        tx.send(chunk(0, 16)).await.unwrap();
        let manifest = recording_manifest(RecordingId::random());
        tx.send(StorageJob::Finish(Box::new(manifest.clone())))
            .await
            .unwrap();
        let failure = storage.await.unwrap().unwrap_err();
        assert_eq!(failure.manifest.map(|m| *m), Some(manifest));
    }

    #[tokio::test(start_paused = true)]
    async fn a_track_over_its_share_is_shed_and_the_others_are_stored() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let shed = Arc::new(ShedTracks::default());
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(run_storage(
            Arc::clone(&sink),
            key("r/manifest.json"),
            rx,
            Arc::clone(&shed),
        ));
        let mb = 1 << 20;
        tx.send(chunk_of(1, 0, 16)).await.unwrap();
        for i in 0..2 * STORAGE_BUFFER_BYTES / mb {
            tx.send(chunk_of(0, i, mb)).await.unwrap();
            tx.send(chunk_of(1, i + 1, 16)).await.unwrap();
        }
        assert!(shed.contains(track(0)));
        assert!(!shed.contains(track(1)));
        sink.heal();
        drop(tx);
        assert!(matches!(storage.await.unwrap(), Ok(None)));
        let stored = |of: usize| {
            let prefix = format!("r/parts/p{of}-0/");
            sink.keys()
                .iter()
                .filter(|k| k.starts_with(&prefix))
                .count()
        };
        assert_eq!(stored(1), 2 * STORAGE_BUFFER_BYTES / mb + 1);
        assert_eq!(stored(0), 0);
    }
}
