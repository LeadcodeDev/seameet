use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::warn;

use super::key::ObjectKey;
use super::manifest::Manifest;
use super::sink::{put_with_retry, redact, RecordingSink};
use super::{STORAGE_BUFFER_BYTES, STORAGE_RETRY_BUDGET};

pub(crate) enum StorageJob {
    Manifest(Bytes),
    Chunk {
        key: ObjectKey,
        bytes: Bytes,
        manifest: Bytes,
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
            StorageJob::Chunk {
                bytes, manifest, ..
            } => bytes.len() + manifest.len(),
            StorageJob::Finish(_) => 0,
        }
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
        StorageJob::Chunk {
            key,
            bytes,
            manifest,
        } => {
            put(sink, &key, bytes).await?;
            put(sink, manifest_key, manifest).await?;
        }
        StorageJob::Finish(manifest) => return Ok(Some(*manifest)),
    }
    Ok(None)
}

async fn drive<S: RecordingSink>(
    sink: &S,
    manifest_key: &ObjectKey,
    jobs: &mut mpsc::Receiver<StorageJob>,
    pending: &mut VecDeque<StorageJob>,
) -> Result<Option<Manifest>, String> {
    let mut buffered = 0;
    loop {
        let job = match pending.pop_front() {
            Some(job) => {
                buffered -= job.len();
                job
            }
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
                Some(next) = jobs.recv() => {
                    buffered += next.len();
                    pending.push_back(next);
                    if buffered > STORAGE_BUFFER_BYTES {
                        return Err("storage buffer full".to_owned());
                    }
                }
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
) -> Result<Option<Manifest>, StorageFailure> {
    let mut pending = VecDeque::new();
    let reason = match drive(&*sink, &manifest_key, &mut jobs, &mut pending).await {
        Ok(stored) => return Ok(stored),
        Err(reason) => reason,
    };
    jobs.close();
    let manifest = pending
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

    #[tokio::test(start_paused = true)]
    async fn chunk_is_written_before_its_manifest() {
        let sink = Arc::new(MemorySink::default());
        let (tx, rx) = mpsc::channel(4);
        tx.send(StorageJob::Chunk {
            key: key("r/parts/p-0/00000.opus"),
            bytes: Bytes::from_static(b"chunk"),
            manifest: Bytes::from_static(b"manifest"),
        })
        .await
        .unwrap();
        drop(tx);
        let result = run_storage(Arc::clone(&sink), key("r/manifest.json"), rx).await;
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
        StorageJob::Chunk {
            key: key(&format!("r/parts/p-0/{i:05}.opus")),
            bytes: Bytes::from(vec![0; len]),
            manifest: Bytes::from_static(b"manifest"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_three_second_outage_loses_no_chunk() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(run_storage(Arc::clone(&sink), key("r/manifest.json"), rx));
        for i in 0..8 {
            tx.send(chunk(i, 16)).await.unwrap();
        }
        sleep(Duration::from_secs(3)).await;
        sink.heal();
        drop(tx);
        assert!(matches!(storage.await.unwrap(), Ok(None)));
        for i in 0..8 {
            assert!(sink.object(&format!("r/parts/p-0/{i:05}.opus")).is_some());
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
        let failure = run_storage(Arc::clone(&sink), key("r/manifest.json"), rx)
            .await
            .unwrap_err();
        assert_eq!(failure.reason, "put r/manifest.json: storage backend error");
        assert!(start.elapsed() > STORAGE_RETRY_BUDGET - Duration::from_secs(30));
        assert!(start.elapsed() <= STORAGE_RETRY_BUDGET);
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_buffer_fails_the_storage() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        let storage = tokio::spawn(run_storage(Arc::clone(&sink), key("r/manifest.json"), rx));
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
        let storage = tokio::spawn(run_storage(Arc::clone(&sink), key("r/manifest.json"), rx));
        tx.send(chunk(0, 16)).await.unwrap();
        let manifest = recording_manifest(RecordingId::random());
        tx.send(StorageJob::Finish(Box::new(manifest.clone())))
            .await
            .unwrap();
        let failure = storage.await.unwrap().unwrap_err();
        assert_eq!(failure.manifest.map(|m| *m), Some(manifest));
    }
}
