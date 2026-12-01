use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use tokio::time::{sleep, timeout, Instant};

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

    /// Returns each first key segment that has objects under it, once, in
    /// any order; an empty sink returns an empty list.
    fn list_prefixes(&self) -> impl Future<Output = Result<Vec<ObjectKey>, SinkError>> + Send;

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

pub(crate) fn redact(error: &SinkError) -> &'static str {
    match error {
        SinkError::InvalidKey(_) => "invalid key",
        SinkError::NotFound(_) => "not found",
        SinkError::Backend(source) => match source.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::TimedOut => "timed out",
            _ => "storage backend error",
        },
    }
}

const FIRST_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);
pub(crate) const SHORT_RETRY_BUDGET: Duration = Duration::from_millis(1750);
pub(crate) const PUT_TIMEOUT: Duration = Duration::from_secs(30);

async fn put_once<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
    body: Bytes,
) -> Result<(), SinkError> {
    match timeout(PUT_TIMEOUT, sink.put(key, body)).await {
        Ok(result) => result,
        Err(_) => Err(SinkError::Backend(Box::new(std::io::Error::from(
            std::io::ErrorKind::TimedOut,
        )))),
    }
}

pub(crate) async fn put_with_retry<S: RecordingSink>(
    sink: &S,
    key: &ObjectKey,
    body: Bytes,
    budget: Duration,
) -> Result<(), SinkError> {
    let start = Instant::now();
    let mut delay = FIRST_RETRY_DELAY;
    loop {
        match put_once(sink, key, body.clone()).await {
            Err(SinkError::Backend(_)) if start.elapsed() + delay <= budget => {
                sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY_DELAY);
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::testing::MemorySink;

    fn key() -> ObjectKey {
        ObjectKey::new("r/manifest.json").unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn put_with_retry_tries_four_times_then_fails() {
        let sink = MemorySink::failing_after(0);
        let start = Instant::now();
        let result =
            put_with_retry(&sink, &key(), Bytes::from_static(b"x"), SHORT_RETRY_BUDGET).await;
        assert!(matches!(result, Err(SinkError::Backend(_))));
        assert_eq!(sink.ops().len(), 4);
        assert!(sink.ops().iter().all(|op| op.starts_with("put ")));
        assert_eq!(start.elapsed(), Duration::from_millis(1750));
    }

    #[tokio::test(start_paused = true)]
    async fn put_with_retry_backs_off_until_the_budget() {
        let sink = MemorySink::failing_after(0);
        let start = Instant::now();
        let budget = Duration::from_secs(60);
        let result = put_with_retry(&sink, &key(), Bytes::from_static(b"x"), budget).await;
        assert!(matches!(result, Err(SinkError::Backend(_))));
        assert_eq!(sink.ops().len(), 12);
        assert_eq!(start.elapsed(), Duration::from_millis(55_750));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_put_times_out_and_is_retried() {
        let sink = MemorySink::hanging();
        let start = Instant::now();
        let key = key();
        let put = put_with_retry(&sink, &key, Bytes::from_static(b"x"), SHORT_RETRY_BUDGET);
        let result = tokio::time::timeout(Duration::from_secs(600), put).await;
        let Ok(Err(error)) = result else {
            panic!("put did not fail");
        };
        assert_eq!(redact(&error), "timed out");
        assert_eq!(start.elapsed(), PUT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn put_with_retry_recovers_on_the_third_attempt() {
        let sink = MemorySink::failing_after(0);
        let body = Bytes::from_static(b"x");
        let key = key();
        let retry = put_with_retry(&sink, &key, body.clone(), SHORT_RETRY_BUDGET);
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
