use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use tokio::time::sleep;

use super::key::ObjectKey;

/// Object storage used by recordings.
pub trait RecordingSink: Send + Sync + 'static {
    /// Writer returned by [`RecordingSink::create`].
    type Writer: SinkWriter;

    /// Stores `body` under `key`, replacing any existing object.
    fn put(
        &self,
        key: &ObjectKey,
        body: Bytes,
    ) -> impl Future<Output = Result<(), SinkError>> + Send;

    /// Reads the object at `key`; a missing object is [`SinkError::NotFound`].
    fn get(&self, key: &ObjectKey) -> impl Future<Output = Result<Bytes, SinkError>> + Send;

    /// Starts a streamed object that becomes visible only after `finish`.
    fn create(
        &self,
        key: &ObjectKey,
    ) -> impl Future<Output = Result<Self::Writer, SinkError>> + Send;

    /// Removes every object under `{prefix}/`; a missing prefix is `Ok`.
    fn delete_prefix(
        &self,
        prefix: &ObjectKey,
    ) -> impl Future<Output = Result<(), SinkError>> + Send;
}

/// Streamed object under construction.
pub trait SinkWriter: Send + 'static {
    /// Appends `chunk` to the object.
    fn write(&mut self, chunk: Bytes) -> impl Future<Output = Result<(), SinkError>> + Send;

    /// Publishes the object.
    fn finish(self) -> impl Future<Output = Result<(), SinkError>> + Send;

    /// Discards the object, leaving nothing behind.
    fn abort(self) -> impl Future<Output = Result<(), SinkError>> + Send;
}

/// Storage failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SinkError {
    /// The key is not a valid [`ObjectKey`].
    #[error("invalid object key {0:?}")]
    InvalidKey(String),
    /// The object does not exist.
    #[error("object {0} not found")]
    NotFound(ObjectKey),
    /// Error from the storage backend.
    #[error("storage backend: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

pub(crate) const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

pub(crate) async fn put_with_retry<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
    body: Bytes,
) -> Result<(), SinkError> {
    for delay in RETRY_DELAYS {
        match sink.put(key, body.clone()).await {
            Err(SinkError::Backend(_)) => sleep(delay).await,
            other => return other,
        }
    }
    sink.put(key, body).await
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;

    use super::*;
    use crate::recording::testing::MemorySink;

    fn key() -> ObjectKey {
        ObjectKey::new("r/manifest.json").unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn put_with_retry_tries_four_times_then_fails() {
        let sink = MemorySink::failing_after(0);
        let start = Instant::now();
        let result = put_with_retry(&sink, &key(), Bytes::from_static(b"x")).await;
        assert!(matches!(result, Err(SinkError::Backend(_))));
        assert_eq!(sink.ops().len(), 4);
        assert!(sink.ops().iter().all(|op| op.starts_with("put ")));
        assert_eq!(start.elapsed(), Duration::from_millis(1750));
    }

    #[tokio::test(start_paused = true)]
    async fn put_with_retry_recovers_on_the_third_attempt() {
        let sink = MemorySink::failing_after(0);
        let body = Bytes::from_static(b"x");
        let key = key();
        let retry = put_with_retry(&sink, &key, body.clone());
        let heal = async {
            sleep(Duration::from_millis(600)).await;
            sink.heal();
        };
        let (result, ()) = tokio::join!(retry, heal);
        result.unwrap();
        assert_eq!(sink.ops().len(), 3);
        assert_eq!(sink.object("r/manifest.json"), Some(body));
    }
}
