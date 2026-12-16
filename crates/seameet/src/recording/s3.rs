use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::buffered::BufWriter;
use object_store::path::Path;
use object_store::{Error as StoreError, ObjectStore, ObjectStoreExt, PutPayload};
use tokio::io::AsyncWriteExt;

use super::key::ObjectKey;
use super::sink::{RecordingSink, SinkError, SinkWriter};

const WRITER_CAPACITY: usize = 5 << 20;

/// Connection settings of an [`S3Sink`].
#[derive(Clone)]
#[non_exhaustive]
pub struct S3SinkConfig {
    /// Bucket holding the recordings.
    pub bucket: String,
    /// Region used to sign requests.
    pub region: String,
    /// Custom endpoint; when set, requests are path-style.
    pub endpoint: Option<String>,
    /// Access key id.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: String,
    /// Allows a plain `http` endpoint.
    pub allow_http: bool,
    /// Path prepended to every key.
    pub prefix: Option<String>,
}

impl S3SinkConfig {
    /// Settings for `bucket` in `region` with these credentials, on AWS,
    /// over https and without prefix. Set the other fields afterwards.
    pub fn new(
        bucket: impl Into<String>,
        region: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        Self {
            bucket: bucket.into(),
            region: region.into(),
            endpoint: None,
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            allow_http: false,
            prefix: None,
        }
    }
}

impl fmt::Debug for S3SinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3SinkConfig")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field("allow_http", &self.allow_http)
            .field("prefix", &self.prefix)
            .finish()
    }
}

/// Sink storing objects in an S3-compatible bucket.
pub struct S3Sink {
    store: Arc<AmazonS3>,
    prefix: Option<Path>,
}

/// Streamed upload: a single PUT when small, a multipart upload otherwise.
pub struct S3Writer {
    inner: BufWriter,
}

fn backend(e: StoreError) -> SinkError {
    SinkError::Backend(Box::new(e))
}

fn lookup(key: &ObjectKey, e: StoreError) -> SinkError {
    match e {
        StoreError::NotFound { .. } => SinkError::NotFound(key.clone()),
        e => backend(e),
    }
}

impl S3Sink {
    /// Builds a sink from `config`.
    pub fn new(config: S3SinkConfig) -> Result<Self, SinkError> {
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(config.bucket)
            .with_region(config.region)
            .with_access_key_id(config.access_key_id)
            .with_secret_access_key(config.secret_access_key)
            .with_allow_http(config.allow_http);
        if let Some(endpoint) = config.endpoint {
            builder = builder
                .with_endpoint(endpoint)
                .with_virtual_hosted_style_request(false);
        }
        let prefix = config
            .prefix
            .as_deref()
            .map(Path::parse)
            .transpose()
            .map_err(|e| SinkError::Backend(Box::new(e)))?;
        Ok(Self {
            store: Arc::new(builder.build().map_err(backend)?),
            prefix,
        })
    }

    fn path(&self, key: &ObjectKey) -> Path {
        match &self.prefix {
            Some(prefix) => Path::from(format!("{prefix}/{key}")),
            None => Path::from(key.as_str()),
        }
    }

    fn key(&self, location: &Path) -> Option<ObjectKey> {
        let full = location.as_ref();
        let relative = match &self.prefix {
            Some(prefix) => full.strip_prefix(prefix.as_ref())?.strip_prefix('/')?,
            None => full,
        };
        ObjectKey::new(relative).ok()
    }
}

impl RecordingSink for S3Sink {
    type Writer = S3Writer;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        self.store
            .put(&self.path(key), PutPayload::from(body))
            .await
            .map(drop)
            .map_err(backend)
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        let result = self
            .store
            .get(&self.path(key))
            .await
            .map_err(|e| lookup(key, e))?;
        result.bytes().await.map_err(|e| lookup(key, e))
    }

    async fn create(&self, key: &ObjectKey) -> Result<S3Writer, SinkError> {
        let store: Arc<dyn ObjectStore> = self.store.clone();
        Ok(S3Writer {
            inner: BufWriter::with_capacity(store, self.path(key), WRITER_CAPACITY),
        })
    }

    async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
        let listing = self
            .store
            .list_with_delimiter(self.prefix.as_ref())
            .await
            .map_err(backend)?;
        Ok(listing
            .common_prefixes
            .iter()
            .filter_map(|path| path.filename().and_then(|name| ObjectKey::new(name).ok()))
            .collect())
    }

    async fn list(&self, prefix: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
        let path = self.path(prefix);
        let mut listing = self.store.list(Some(&path));
        let mut keys = Vec::new();
        while let Some(meta) = listing.try_next().await.map_err(backend)? {
            keys.extend(self.key(&meta.location));
        }
        Ok(keys)
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
        match self.store.delete(&self.path(key)).await {
            Ok(()) | Err(StoreError::NotFound { .. }) => Ok(()),
            Err(e) => Err(backend(e)),
        }
    }

    async fn delete_prefix(&self, prefix: &ObjectKey) -> Result<(), SinkError> {
        let path = self.path(prefix);
        let mut listing = self.store.list(Some(&path));
        while let Some(meta) = listing.try_next().await.map_err(backend)? {
            self.store.delete(&meta.location).await.map_err(backend)?;
        }
        Ok(())
    }
}

impl SinkWriter for S3Writer {
    async fn write(&mut self, chunk: Bytes) -> Result<(), SinkError> {
        self.inner.put(chunk).await.map_err(backend)
    }

    async fn finish(mut self) -> Result<(), SinkError> {
        self.inner
            .shutdown()
            .await
            .map_err(|e| SinkError::Backend(Box::new(e)))
    }

    async fn abort(mut self) -> Result<(), SinkError> {
        self.inner.abort().await.map_err(backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_credentials() {
        let config = S3SinkConfig {
            bucket: "b".into(),
            region: "r".into(),
            endpoint: None,
            access_key_id: "AKIDVALUE".into(),
            secret_access_key: "SECRETVALUE".into(),
            allow_http: false,
            prefix: None,
        };
        let shown = format!("{config:?}");
        assert!(!shown.contains("AKIDVALUE"));
        assert!(!shown.contains("SECRETVALUE"));
    }
}
