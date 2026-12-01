use std::io;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::key::ObjectKey;
use super::sink::{RecordingSink, SinkError, SinkWriter};

/// Sink storing objects as files under a root directory.
pub struct FsSink {
    root: PathBuf,
}

impl FsSink {
    /// Creates a sink rooted at `root`; directories are created on demand.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, key: &ObjectKey) -> PathBuf {
        self.root.join(key.as_str())
    }
}

/// Writer that streams into `{dest}.partial` and renames on finish.
pub struct FsWriter {
    file: File,
    partial: PathBuf,
    dest: PathBuf,
}

fn backend(e: io::Error) -> SinkError {
    SinkError::Backend(Box::new(e))
}

fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

async fn open_partial(dest: &Path) -> Result<(File, PathBuf), SinkError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).await.map_err(backend)?;
    }
    let partial = partial_path(dest);
    let file = File::create(&partial).await.map_err(backend)?;
    Ok((file, partial))
}

async fn commit(mut file: File, partial: &Path, dest: &Path) -> Result<(), SinkError> {
    file.flush().await.map_err(backend)?;
    file.sync_all().await.map_err(backend)?;
    drop(file);
    fs::rename(partial, dest).await.map_err(backend)?;
    sync_parent(dest).await
}

#[cfg(unix)]
async fn sync_parent(dest: &Path) -> Result<(), SinkError> {
    match dest.parent() {
        Some(parent) => File::open(parent)
            .await
            .map_err(backend)?
            .sync_all()
            .await
            .map_err(backend),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
async fn sync_parent(_: &Path) -> Result<(), SinkError> {
    Ok(())
}

impl RecordingSink for FsSink {
    type Writer = FsWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        let dest = self.path(key);
        let (mut file, partial) = open_partial(&dest).await?;
        file.write_all(&body).await.map_err(backend)?;
        commit(file, &partial, &dest).await
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        match fs::read(self.path(key)).await {
            Ok(data) => Ok(data.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(SinkError::NotFound(key.clone())),
            Err(e) => Err(backend(e)),
        }
    }

    async fn create(&self, key: &ObjectKey) -> Result<FsWriter, SinkError> {
        let dest = self.path(key);
        let (file, partial) = open_partial(&dest).await?;
        Ok(FsWriter {
            file,
            partial,
            dest,
        })
    }

    async fn delete_prefix(&self, prefix: &ObjectKey) -> Result<(), SinkError> {
        match fs::remove_dir_all(self.path(prefix)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(backend(e)),
        }
    }
}

impl SinkWriter for FsWriter {
    async fn write(&mut self, chunk: Bytes) -> Result<(), SinkError> {
        self.file.write_all(&chunk).await.map_err(backend)
    }

    async fn finish(self) -> Result<(), SinkError> {
        commit(self.file, &self.partial, &self.dest).await
    }

    async fn abort(self) -> Result<(), SinkError> {
        drop(self.file);
        match fs::remove_file(&self.partial).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(backend(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn committed_objects_are_readable_and_leave_no_partial() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path());
        let put = ObjectKey::new("r/manifest.json").unwrap();
        let streamed = ObjectKey::new("r/tracks/a.opus").unwrap();
        sink.put(&put, Bytes::from_static(b"{}")).await.unwrap();
        let mut writer = sink.create(&streamed).await.unwrap();
        writer.write(Bytes::from_static(b"ab")).await.unwrap();
        writer.finish().await.unwrap();
        assert_eq!(sink.get(&put).await.unwrap(), Bytes::from_static(b"{}"));
        assert_eq!(
            sink.get(&streamed).await.unwrap(),
            Bytes::from_static(b"ab")
        );
        assert!(!partial_path(&sink.path(&put)).exists());
        assert!(!partial_path(&sink.path(&streamed)).exists());
    }
}
