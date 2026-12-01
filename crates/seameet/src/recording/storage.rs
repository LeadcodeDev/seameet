use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;

use super::key::ObjectKey;
use super::manifest::Manifest;
use super::sink::{put_with_retry, RecordingSink};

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
}

async fn put<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
    body: Bytes,
) -> Result<(), StorageFailure> {
    put_with_retry(sink, key, body)
        .await
        .map_err(|error| StorageFailure {
            reason: format!("{key}: {error}"),
        })
}

pub(crate) async fn run_storage<S: RecordingSink>(
    sink: Arc<S>,
    manifest_key: ObjectKey,
    mut jobs: mpsc::Receiver<StorageJob>,
) -> Result<Option<Manifest>, StorageFailure> {
    while let Some(job) = jobs.recv().await {
        match job {
            StorageJob::Manifest(manifest) => put(&*sink, &manifest_key, manifest).await?,
            StorageJob::Chunk {
                key,
                bytes,
                manifest,
            } => {
                put(&*sink, &key, bytes).await?;
                put(&*sink, &manifest_key, manifest).await?;
            }
            StorageJob::Finish(manifest) => return Ok(Some(*manifest)),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;
    use crate::recording::testing::MemorySink;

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

    #[tokio::test(start_paused = true)]
    async fn four_failed_attempts_fail_the_storage() {
        let sink = Arc::new(MemorySink::failing_after(0));
        let (tx, rx) = mpsc::channel(4);
        tx.send(StorageJob::Manifest(Bytes::from_static(b"m")))
            .await
            .unwrap();
        let start = Instant::now();
        let failure = run_storage(Arc::clone(&sink), key("r/manifest.json"), rx)
            .await
            .unwrap_err();
        assert!(failure.reason.contains("r/manifest.json"));
        assert_eq!(sink.ops().len(), 4);
        assert_eq!(start.elapsed(), Duration::from_millis(1750));
        drop(tx);
    }
}
